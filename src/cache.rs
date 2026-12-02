//! Cached `initialize` result and list answers, one file per server and key.

use crate::log::log;
use crate::server::{self, Spec};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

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

/// Server names become file names, so keep them plain.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
        && !name.starts_with('.')
}

fn resolve(cmd: &str) -> Option<PathBuf> {
    if cmd.contains('/') {
        return Some(PathBuf::from(cmd));
    }
    env::split_paths(&env::var_os("PATH")?).map(|d| d.join(cmd)).find(|p| p.is_file())
}

fn hash_file(h: &mut DefaultHasher, path: &Path) {
    path.hash(h);
    match fs::metadata(path) {
        // metadata() follows symlinks: an updated target changes the key.
        Ok(m) => (m.mtime(), m.mtime_nsec(), m.size(), m.ino()).hash(h),
        Err(_) => "missing".hash(h),
    }
}

pub fn file_for(cache_dir: &Path, name: &str, spec: &Spec, protocol: &str) -> PathBuf {
    let mut h = DefaultHasher::new();
    env!("CARGO_PKG_VERSION").hash(&mut h);
    (&spec.command, &spec.args, &spec.env, &spec.cwd, protocol).hash(&mut h);
    if let Some(p) = resolve(&spec.command) {
        hash_file(&mut h, &p);
    }
    for k in &spec.key_files {
        hash_file(&mut h, Path::new(k));
    }
    cache_dir.join(format!("{name}-{:016x}.json", h.finish()))
}

/// Start the server, record its answers, and stop it.
fn probe(name: &str, spec: &Spec, init_params: &Value) -> Result<Value, String> {
    let (mut srv, mut out) = server::spawn(name, spec)
        .map_err(|e| server::explain(&format!("cannot start `{}`: {e}", spec.command), &[]))?;
    let (done, watchdog) = mpsc::channel::<()>();
    let child = srv.killer();
    let timed_out = Arc::new(AtomicBool::new(false));
    {
        let timed_out = Arc::clone(&timed_out);
        thread::spawn(move || {
            if let Err(RecvTimeoutError::Timeout) = watchdog.recv_timeout(PROBE_TIMEOUT) {
                timed_out.store(true, Ordering::SeqCst);
                if let Ok(mut c) = child.lock() {
                    let _ = c.kill();
                }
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
    fs::write(&tmp, serde_json::to_vec(data).unwrap_or_default()).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}

fn remove_stale(cache_dir: &Path, name: &str, keep: &Path) {
    let Ok(entries) = fs::read_dir(cache_dir) else { return };
    for e in entries.flatten() {
        let fname = e.file_name();
        let Some(f) = fname.to_str() else { continue };
        let Some(rest) = f.strip_prefix(name).and_then(|r| r.strip_prefix('-')) else { continue };
        let is_ours = rest.len() == 21 && rest.ends_with(".json") && rest[..16].bytes().all(|b| b.is_ascii_hexdigit());
        if is_ours && e.path() != keep {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// One lock per server name, so two sessions opening together probe once.
#[derive(Default)]
pub struct Cache {
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    protocols: Mutex<HashSet<String>>,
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
            let _ = fs::create_dir_all(cache_dir);
            let _ = write_atomic(&cache_dir.join(PROTOCOLS_FILE), &json!(all));
        }
    }

    pub fn load(&self, cache_dir: &Path, name: &str, spec: &Spec, init_params: &Value) -> Result<Value, String> {
        let protocol = init_params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
        let path = file_for(cache_dir, name, spec, protocol);
        self.remember_protocol(cache_dir, protocol);
        let lock = {
            let mut m = self.locks.lock().unwrap_or_else(|p| p.into_inner());
            Arc::clone(m.entry(name.to_string()).or_default())
        };
        let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        if let Ok(text) = fs::read(&path) {
            if let Ok(v) = serde_json::from_slice::<Value>(&text) {
                if v.get("initialize").is_some() && v.get("lists").is_some() {
                    return Ok(v);
                }
            }
        }
        let data = probe(name, spec, init_params)?;
        fs::create_dir_all(cache_dir).map_err(|e| e.to_string())?;
        write_atomic(&path, &data)?;
        remove_stale(cache_dir, name, &path);
        let n: usize = data["lists"]
            .as_object()
            .map(|l| l.values().filter_map(|v| v.as_object()?.values().next()?.as_array().map(Vec::len)).sum())
            .unwrap_or(0);
        log!("{name}: cached {n} list entries");
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::valid_name;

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
}
