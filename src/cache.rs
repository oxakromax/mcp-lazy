//! Cached `initialize` result and list answers, one file per server and key.

use crate::log::log;
use crate::proc;
use crate::server::{self, Spec};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// List methods answered from the cache, with the capability that enables them
/// and the field holding their items.
pub const LIST_METHODS: [(&str, &str, &str); 4] = [
    ("tools/list", "tools", "tools"),
    ("prompts/list", "prompts", "prompts"),
    ("resources/list", "resources", "resources"),
    ("resources/templates/list", "resources", "resourceTemplates"),
];

const PROBE_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_PAGES: usize = 100;
const PROTOCOLS_FILE: &str = "protocols.json";
/// Longest wait between periodic probes of a server that keeps failing.
const MAX_BACKOFF: Duration = Duration::from_secs(30 * 60);

/// Server names become file names, so keep them plain.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
        && !name.starts_with('.')
}

fn hash_file(h: &mut DefaultHasher, path: &Path) {
    path.hash(h);
    match fs::metadata(path) {
        // metadata() follows symlinks: an updated target changes the key.
        Ok(m) => {
            (m.modified().ok(), m.len()).hash(h);
            #[cfg(unix)]
            std::os::unix::fs::MetadataExt::ino(&m).hash(h);
        }
        Err(_) => "missing".hash(h),
    }
}

/// The part of the key that depends on the server's settings and files.
fn spec_hash(spec: &Spec) -> String {
    let mut h = DefaultHasher::new();
    env!("CARGO_PKG_VERSION").hash(&mut h);
    (&spec.command, &spec.args, &spec.env, &spec.cwd).hash(&mut h);
    // A cached probe failure may include stderr from before capture was disabled.
    if !spec.capture_stderr {
        "no-stderr".hash(&mut h);
    }
    if let Some(p) = proc::resolve_command(&spec.command) {
        hash_file(&mut h, &p);
    }
    for k in &spec.key_files {
        hash_file(&mut h, Path::new(k));
    }
    format!("{:016x}", h.finish())
}

/// `NAME-SPEC-PROTOCOL.json`: one entry per protocol version clients speak, so
/// sessions on different versions do not drop each other's entries.
pub fn file_for(cache_dir: &Path, name: &str, spec: &Spec, protocol: &str) -> PathBuf {
    let mut h = DefaultHasher::new();
    protocol.hash(&mut h);
    cache_dir.join(format!("{name}-{}-{:016x}.json", spec_hash(spec), h.finish()))
}

/// Start the server, record its answers, and stop it.
fn probe(name: &str, spec: &Spec, init_params: &Value) -> Result<Value, String> {
    let (mut srv, mut out) = server::spawn(name, spec)
        .map_err(|e| server::explain(&format!("cannot start `{}`: {e}", spec.command), &[]))?;
    let (done, watchdog) = mpsc::channel::<()>();
    let kill = srv.killer();
    let timed_out = Arc::new(AtomicBool::new(false));
    {
        let timed_out = Arc::clone(&timed_out);
        thread::spawn(move || {
            if let Err(RecvTimeoutError::Timeout) = watchdog.recv_timeout(PROBE_TIMEOUT) {
                timed_out.store(true, Ordering::SeqCst);
                kill();
            }
        });
    }
    let result = (|| -> Result<Value, String> {
        let init = server::handshake(&mut srv, &mut out, init_params)?;
        let caps = init.get("capabilities").cloned().unwrap_or(Value::Null);
        let mut lists = Map::new();
        for (method, cap, field) in LIST_METHODS {
            if caps.get(cap).is_none() {
                continue;
            }
            let mut items = Vec::new();
            let mut cursor: Option<Value> = None;
            let mut ok = true;
            for page in 0..MAX_PAGES {
                let params = match &cursor {
                    Some(c) => json!({ "cursor": c }),
                    None => json!({}),
                };
                let r = server::request(&mut srv, &mut out, &format!("mcp-lazy-probe-{page}"), method, params)?;
                let Some(res) = r.get("result") else {
                    ok = false;
                    break;
                };
                if let Some(a) = res.get(field).and_then(Value::as_array) {
                    items.extend(a.iter().cloned());
                }
                cursor = res.get("nextCursor").filter(|c| !c.is_null()).cloned();
                if cursor.is_none() {
                    break;
                }
            }
            if ok {
                lists.insert(method.to_string(), json!({ field: items }));
            }
        }
        Ok(json!({ "initialize": init, "lists": lists }))
    })();
    drop(done);
    let result = result.map_err(|e| {
        if timed_out.load(Ordering::SeqCst) {
            srv.explain(&format!("the server did not answer within {}s", PROBE_TIMEOUT.as_secs()))
        } else {
            srv.explain(&e)
        }
    });
    srv.finish();
    result
}

fn write_atomic(path: &Path, data: &Value) -> Result<(), String> {
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    crate::paths::open_private(&tmp, fs::OpenOptions::new().write(true).create(true).truncate(true))
        .and_then(|mut f| std::io::Write::write_all(&mut f, &serde_json::to_vec(data).unwrap_or_default()))
        .map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}

fn is_hash(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Remove `name`'s entries for other settings (and those of the old
/// `NAME-HASH.json` format); keep the other protocol versions of `keep`.
fn remove_stale(cache_dir: &Path, name: &str, keep: &Path) {
    let Some(spec) =
        keep.file_name().and_then(|f| f.to_str()).and_then(|f| f.strip_prefix(name)).and_then(|r| r.get(1..17))
    else {
        return;
    };
    let Ok(entries) = fs::read_dir(cache_dir) else { return };
    for e in entries.flatten() {
        let fname = e.file_name();
        let Some(f) = fname.to_str() else { continue };
        let Some(rest) = f.strip_prefix(name).and_then(|r| r.strip_prefix('-')).and_then(|r| r.strip_suffix(".json"))
        else {
            continue;
        };
        // Exact shapes only: `a-b-HASH.json` belongs to the server `a-b`, not `a`.
        let stale = match rest.split_once('-') {
            None => is_hash(rest),
            Some((s, p)) => is_hash(s) && is_hash(p) && s != spec,
        };
        if stale {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// The last failed probe of one cache entry.
#[derive(Clone)]
pub struct Failure {
    pub error: String,
    pub at: Instant,
    /// Failed probes in a row.
    pub attempts: u32,
}

impl Failure {
    /// How long periodic checks leave the entry alone: `base`, doubled for each
    /// further failure, up to `MAX_BACKOFF`.
    fn backoff(&self, base: Duration) -> Duration {
        base.saturating_mul(1 << self.attempts.saturating_sub(1).min(16)).min(MAX_BACKOFF)
    }
}

/// One lock per server name, so two sessions opening together probe once.
#[derive(Default)]
pub struct Cache {
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    protocols: Mutex<HashSet<String>>,
    /// Failed probes by cache entry, in memory only: a new daemon tries again.
    failures: Mutex<HashMap<PathBuf, Failure>>,
}

/// Protocol versions clients have asked for, so `warmup` can fill the right cache entries.
pub fn known_protocols(cache_dir: &Path) -> Vec<String> {
    fs::read(cache_dir.join(PROTOCOLS_FILE))
        .ok()
        .and_then(|t| serde_json::from_slice::<Vec<String>>(&t).ok())
        .unwrap_or_default()
}

impl Cache {
    fn remember_protocol(&self, cache_dir: &Path, protocol: &str) {
        if protocol.is_empty() || !self.protocols.lock().unwrap_or_else(|p| p.into_inner()).insert(protocol.into()) {
            return;
        }
        let mut all = known_protocols(cache_dir);
        if !all.iter().any(|p| p == protocol) {
            all.push(protocol.to_string());
            let _ = crate::paths::private_dir(cache_dir);
            let _ = write_atomic(&cache_dir.join(PROTOCOLS_FILE), &json!(all));
        }
    }

    /// The cached answers, probing the server if there are none.
    pub fn load(&self, cache_dir: &Path, name: &str, spec: &Spec, init_params: &Value) -> Result<Value, String> {
        self.load_after(cache_dir, name, spec, init_params, None).map(|v| v.unwrap_or_default())
    }

    /// `load` for periodic checks: after a failed probe, the entry is not probed
    /// again for `base`, doubled after each further failure. `None` while waiting.
    pub fn refresh(
        &self,
        cache_dir: &Path,
        name: &str,
        spec: &Spec,
        init_params: &Value,
        base: Duration,
    ) -> Result<Option<Value>, String> {
        self.load_after(cache_dir, name, spec, init_params, Some(base))
    }

    /// The last failed probe of the entry these settings use, if it has not worked since.
    pub fn failure(&self, cache_dir: &Path, name: &str, spec: &Spec, init_params: &Value) -> Option<Failure> {
        let protocol = init_params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
        let path = file_for(cache_dir, name, spec, protocol);
        self.failures.lock().unwrap_or_else(|p| p.into_inner()).get(&path).cloned()
    }

    fn load_after(
        &self,
        cache_dir: &Path,
        name: &str,
        spec: &Spec,
        init_params: &Value,
        backoff: Option<Duration>,
    ) -> Result<Option<Value>, String> {
        let protocol = init_params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
        let path = file_for(cache_dir, name, spec, protocol);
        self.remember_protocol(cache_dir, protocol);
        let lock = {
            let mut m = self.locks.lock().unwrap_or_else(|p| p.into_inner());
            Arc::clone(m.entry(name.to_string()).or_default())
        };
        let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        if let Ok(text) = fs::read(&path)
            && let Ok(v) = serde_json::from_slice::<Value>(&text)
            && v.get("initialize").is_some()
            && v.get("lists").is_some()
        {
            self.failures.lock().unwrap_or_else(|p| p.into_inner()).remove(&path);
            return Ok(Some(v));
        }
        if let Some(base) = backoff
            && let Some(f) = self.failures.lock().unwrap_or_else(|p| p.into_inner()).get(&path)
            && f.at.elapsed() < f.backoff(base)
        {
            return Ok(None);
        }
        let data = match probe(name, spec, init_params) {
            Ok(d) => {
                self.failures.lock().unwrap_or_else(|p| p.into_inner()).remove(&path);
                d
            }
            Err(e) => {
                let mut failures = self.failures.lock().unwrap_or_else(|p| p.into_inner());
                let attempts = failures.get(&path).map_or(0, |f| f.attempts) + 1;
                failures.insert(path, Failure { error: e.clone(), at: Instant::now(), attempts });
                return Err(e);
            }
        };
        crate::paths::private_dir(cache_dir).map_err(|e| e.to_string())?;
        write_atomic(&path, &data)?;
        remove_stale(cache_dir, name, &path);
        let n: usize = data["lists"]
            .as_object()
            .map(|l| l.values().filter_map(|v| v.as_object()?.values().next()?.as_array().map(Vec::len)).sum())
            .unwrap_or(0);
        log!("{name}: cached {n} list entries");
        Ok(Some(data))
    }
}

#[cfg(test)]
mod tests {
    use super::{Failure, remove_stale, valid_name};
    use std::fs;
    use std::time::{Duration, Instant};

    #[test]
    fn names() {
        assert!(valid_name("filesystem"));
        assert!(valid_name("my_server-2.v1"));
        assert!(!valid_name(""));
        assert!(!valid_name("../etc"));
        assert!(!valid_name(".hidden"));
        assert!(!valid_name("a/b"));
        assert!(!valid_name("with space"));
    }

    #[test]
    fn stale_entries() {
        let dir = std::env::temp_dir().join(format!("mcpl-unit-stale-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (s1, s2, p1, p2) = ("0123456789abcdef", "fedcba9876543210", "00000000000000aa", "00000000000000bb");
        let files = [
            format!("a-{s1}-{p1}.json"),   // kept: the new entry
            format!("a-{s1}-{p2}.json"),   // kept: another protocol version
            format!("a-{s2}-{p1}.json"),   // gone: other settings
            format!("a-{s1}.json"),        // gone: the old format
            format!("a-b-{s2}-{p1}.json"), // kept: server a-b
            format!("a-b-{s1}.json"),      // kept: server a-b, old format
            "a-notes.json".to_string(),    // kept: not ours
        ];
        for f in &files {
            fs::write(dir.join(f), "{}").unwrap();
        }
        remove_stale(&dir, "a", &dir.join(&files[0]));
        let left: Vec<bool> = files.iter().map(|f| dir.join(f).exists()).collect();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(left, [true, true, false, false, true, true, true]);
    }

    #[test]
    fn backoff_doubles_up_to_a_cap() {
        let wait = |attempts| {
            Failure { error: String::new(), at: Instant::now(), attempts }.backoff(Duration::from_secs(30)).as_secs()
        };
        assert_eq!([wait(1), wait(2), wait(3), wait(7), wait(40)], [30, 60, 120, 1800, 1800]);
    }
}
