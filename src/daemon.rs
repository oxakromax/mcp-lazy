//! The shared daemon: one per user, serving every `mcp-lazy connect` of every client.
//!
//! Per connection, while the real server is not running:
//!   * `initialize`, `tools/list`, `prompts/list`, `resources/list` and
//!     `resources/templates/list` are answered from the cache;
//!   * `ping` is answered here; notifications are dropped.
//!
//! The first other request starts the connection's own real server (or, with
//! `"shared": true`, attaches it to the one shared server: see `shared.rs`), repeats the
//! client's `initialize` to it, and from then on bytes pass through unchanged.
//! After `idle_timeout` with no traffic and no request in flight the real
//! server is stopped; the next request starts it again.
//!
//! A start runs on its own thread: meanwhile the connection is served as above
//! and what needs the server waits. A server that has not answered `initialize`
//! after `MCP_LAZY_START_TIMEOUT` is killed and what waited fails; a client that
//! leaves ends the start.
//!
//! Updates: every `UPDATE_CHECK` the session re-reads its entry in servers.json
//! and the cache key (executable, key_files). When the lists changed and the
//! real server is not running, the client gets `notifications/*/list_changed`.
//! A running server is never interrupted; the new version starts after it idles out.

use crate::cache::{Cache, LIST_METHODS, valid_name};
use crate::hub;
use crate::import;
use crate::lifetime::{self, Action};
use crate::log::log;
use crate::paths::Paths;
use crate::server::{self, Server, Spec, encode};
use crate::shared::{Link, Pool, Sink};
use crate::transport::{self, Listener, Pending, Stream};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::process::ChildStdout;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_DAEMON_IDLE_SECS: u64 = 600;
const DEFAULT_UPDATE_CHECK_SECS: u64 = 30;
/// How long a real server started for a request gets to answer `initialize`.
const DEFAULT_START_TIMEOUT_SECS: u64 = 90;

/// Sent instead of a server name by `mcp-lazy update`: stop taking connections,
/// let a new daemon (the new binary) take over, finish the current sessions, exit.
pub const RETIRE: &str = "@retire";
static RETIRING: AtomicBool = AtomicBool::new(false);

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

pub(crate) fn id_key(id: &Value) -> String {
    serde_json::to_string(id).unwrap_or_default()
}

fn env_secs(var: &str, default: u64) -> Duration {
    Duration::from_secs(std::env::var(var).ok().and_then(|v| v.parse().ok()).unwrap_or(default))
}

/// The notification that tells a client to fetch a list again.
fn list_changed_notification(method: &str) -> &'static str {
    match method {
        "tools/list" => "notifications/tools/list_changed",
        "prompts/list" => "notifications/prompts/list_changed",
        _ => "notifications/resources/list_changed",
    }
}

/// Advertise `listChanged` for every list capability: mcp-lazy sends those
/// notifications itself when a server is updated.
fn with_list_changed(mut init: Value) -> Value {
    if let Some(caps) = init.get_mut("capabilities").and_then(Value::as_object_mut) {
        for cap in ["tools", "prompts", "resources"] {
            if let Some(c) = caps.get_mut(cap).and_then(Value::as_object_mut) {
                c.insert("listChanged".into(), Value::Bool(true));
            }
        }
    }
    init
}

/// Every entry of servers.json, unparsed.
pub(crate) fn load_all(paths: &Paths) -> Result<Map<String, Value>, String> {
    let text = fs::read_to_string(&paths.config).map_err(|e| format!("cannot read {}: {e}", paths.config.display()))?;
    match serde_json::from_str(&text).map_err(|e| format!("{}: {e}", paths.config.display()))? {
        Value::Object(m) => Ok(m),
        _ => Err(format!("{}: must be a JSON object", paths.config.display())),
    }
}

/// The entry `name` of servers.json, for a session started in `cwd`.
fn load_spec(paths: &Paths, name: &str, cwd: Option<&str>) -> Result<Spec, String> {
    let all = load_all(paths)?;
    let v = all.get(name).ok_or_else(|| format!("no server named {name:?} in {}", paths.config.display()))?;
    Ok(Spec::from_json(v)?.for_session(cwd))
}

struct Live {
    server: Server,
    /// Requests sent to the server and not answered yet.
    in_flight: HashSet<String>,
    last: Instant,
    generation: u64,
}

pub(crate) struct Daemon {
    pub(crate) paths: Paths,
    pub(crate) cache: Cache,
    active: Mutex<(usize, Instant)>,
    pub(crate) update_check: Duration,
    /// A real server that has not answered `initialize` by then is killed.
    pub(crate) start_timeout: Duration,
    started: Instant,
    /// Every open connection, for `mcp-lazy status`, `keep` and `stop`.
    sessions: Mutex<BTreeMap<u64, Weak<dyn Control>>>,
    next_session: AtomicU64,
    /// Servers with `"shared": true`, one process for all sessions.
    pub(crate) shared: Pool,
}

/// What the daemon can ask of an open connection.
pub(crate) trait Control: Send + Sync {
    fn status(&self) -> Value;
    /// Apply `action` to `server` if this connection serves it.
    fn control(&self, server: &str, action: &Action) -> Option<Result<String, String>>;
}

impl Daemon {
    pub(crate) fn register(&self, c: Weak<dyn Control>) -> u64 {
        let id = self.next_session.fetch_add(1, Ordering::SeqCst);
        lock(&self.sessions).insert(id, c);
        id
    }

    pub(crate) fn unregister(&self, id: u64) {
        lock(&self.sessions).remove(&id);
    }

    /// The live connections; taken out of the lock first, since each takes its own locks.
    fn connections(&self) -> Vec<Arc<dyn Control>> {
        lock(&self.sessions).values().filter_map(Weak::upgrade).collect()
    }

    fn control(&self, server: &str, action: &Action) -> Vec<Result<String, String>> {
        self.connections().iter().filter_map(|c| c.control(server, action)).collect()
    }

    fn status(&self) -> Value {
        let reports: Vec<Value> = self.connections().iter().map(|c| c.status()).collect();
        json!({
            "pid": std::process::id(),
            "version": env!("CARGO_PKG_VERSION"),
            "uptime_secs": self.started.elapsed().as_secs(),
            "socket": transport::endpoint(&self.paths),
            "config": self.paths.config,
            "sessions": reports,
        })
    }
}

/// Resident memory of a process and all its descendants, in KiB (Linux only).
pub(crate) fn rss_kb(pid: u32) -> Option<u64> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let own: u64 =
        status.lines().find_map(|l| l.strip_prefix("VmRSS:"))?.trim().trim_end_matches(" kB").trim().parse().ok()?;
    let mut total = own;
    if let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) {
        for t in tasks.flatten() {
            if let Ok(kids) = fs::read_to_string(t.path().join("children")) {
                for k in kids.split_whitespace().filter_map(|k| k.parse::<u32>().ok()) {
                    total += rss_kb(k).unwrap_or(0);
                }
            }
        }
    }
    Some(total)
}

/// One running server, as `mcp-lazy status` shows it.
pub(crate) fn server_status(pid: u32, last: Instant, in_flight: usize) -> Value {
    json!({"state": "running", "pid": pid, "rss_kb": rss_kb(pid), "idle_secs": last.elapsed().as_secs(), "in_flight": in_flight})
}

struct Session {
    d: Arc<Daemon>,
    name: String,
    /// Started by `mcp-lazy run`: its spec came with the connection, not from servers.json.
    adhoc: bool,
    /// The connector's working directory, for servers.json entries without `cwd`.
    cwd: Option<String>,
    started: Instant,
    spec: Mutex<Spec>,
    writer: Mutex<Stream>,
    /// The same connection, to close it while a write to it is stuck.
    conn: Stream,
    live: Mutex<Option<Live>>,
    /// The client's `initialize` params, repeated to every real server start.
    init_params: Mutex<Option<Value>>,
    /// The lists the client was last given (or told about).
    served: Mutex<Option<Value>>,
    closed: AtomicBool,
    generation: AtomicU64,
    /// Kept up at least until then (`mcp_lazy_lifetime extend`, `mcp-lazy keep`).
    keep_until: Mutex<Option<Instant>>,
    /// `tools/list` requests sent to the live server, to add the lifetime tool to the answer.
    list_ids: Mutex<HashSet<String>>,
    /// For a shared server: this session's attachment, made on its first request.
    link: Mutex<Option<Link>>,
    /// While the real server starts: the client's lines waiting for it, in order.
    starting: Mutex<Option<Vec<Vec<u8>>>>,
    /// Ends a start in progress when the client leaves.
    abort: server::Abort,
}

impl Sink for Session {
    fn receive(&self, mut m: Value) {
        let is_response = m.get("method").is_none() && (m.get("result").is_some() || m.get("error").is_some());
        if let (true, Some(id)) = (is_response, m.get("id").cloned())
            && lock(&self.list_ids).remove(&id_key(&id))
            && m.get("result").is_some()
        {
            m["result"] = self.with_lifetime_tool(m["result"].take());
        }
        self.send(&m);
    }

    fn disconnect(&self) {
        self.closed.store(true, Ordering::SeqCst);
        // Not through `writer`: the write that is stuck holds its lock.
        let _ = self.conn.shutdown(Shutdown::Both);
    }
}

impl Control for Session {
    fn status(&self) -> Value {
        self.status_json()
    }

    fn control(&self, server: &str, action: &Action) -> Option<Result<String, String>> {
        (self.name == server).then(|| self.lifetime(action))
    }
}

impl Session {
    fn lifetime_tool(&self) -> bool {
        lock(&self.spec).lifetime_tool
    }

    fn is_shared(&self) -> bool {
        lock(&self.spec).shared
    }

    /// Send a request to the shared server, attaching to it first if needed.
    fn shared_send(self: &Arc<Self>, msg: Value) -> Result<(), String> {
        let mut link = lock(&self.link);
        if link.is_none() {
            let params = lock(&self.init_params).clone().ok_or("not initialized")?;
            let spec = lock(&self.spec).clone();
            let sink: Weak<dyn Sink> = Arc::downgrade(self) as Weak<dyn Sink>;
            *link = Some(self.d.shared.link(&self.name, &spec, &params, sink, None));
        }
        link.as_ref().expect("just set").send(msg, true)
    }

    /// Updates are picked up only when they cannot cut a call short.
    fn may_update(&self) -> bool {
        if self.is_shared() {
            return lock(&self.link).as_ref().is_none_or(|l| l.in_flight() == 0);
        }
        !self.is_live()
    }

    fn lifetime_state(&self) -> lifetime::State {
        if let Some(l) = lock(&self.link).as_ref() {
            return l.lifetime_state();
        }
        let idle_timeout = lock(&self.spec).idle_timeout;
        let keep_until = *lock(&self.keep_until);
        match lock(&self.live).as_ref() {
            Some(l) => lifetime::State {
                running: true,
                pid: Some(l.server.pid()),
                last: Some(l.last),
                in_flight: l.in_flight.len(),
                idle_timeout,
                keep_until,
            },
            None => lifetime::State { running: false, pid: None, last: None, in_flight: 0, idle_timeout, keep_until },
        }
    }

    fn lifetime(&self, action: &Action) -> Result<String, String> {
        if let Some(l) = lock(&self.link).as_ref() {
            return l.lifetime(&self.name, action);
        }
        let mut st = self.lifetime_state();
        let (text, stop) = lifetime::apply(&self.name, &mut st, action)?;
        *lock(&self.keep_until) = st.keep_until;
        if stop {
            let taken = {
                let mut live = lock(&self.live);
                if live.as_ref().is_some_and(|l| l.in_flight.is_empty()) { live.take() } else { None }
            };
            match taken {
                Some(l) => {
                    log!("{}: stopping the real server on request", self.name);
                    l.server.finish();
                }
                None => return Err(format!("{} got a new call meanwhile; try again", self.name)),
            }
        }
        Ok(text)
    }

    /// Answer `tools/call mcp_lazy_lifetime` here. Returns false for any other message.
    fn lifetime_call(&self, msg: &Value) -> bool {
        if msg.get("method").and_then(Value::as_str) != Some("tools/call")
            || msg.pointer("/params/name").and_then(Value::as_str) != Some(lifetime::TOOL)
            || !self.lifetime_tool()
        {
            return false;
        }
        let Some(id) = msg.get("id") else { return true };
        let args = msg.pointer("/params/arguments").cloned().unwrap_or_else(|| json!({}));
        let result = match Action::from_args(&args).and_then(|a| self.lifetime(&a)) {
            Ok(text) => lifetime::text_result(&text, false),
            Err(e) => lifetime::text_result(&e, true),
        };
        self.send(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
        true
    }

    /// A tools/list answer with the lifetime tool added (to the last page only, so a
    /// paginated listing holds it once).
    fn with_lifetime_tool(&self, mut list: Value) -> Value {
        let more = list.get("nextCursor").is_some_and(|c| !c.is_null());
        if self.lifetime_tool() && !more {
            if !list.get("tools").is_some_and(Value::is_array) {
                list["tools"] = json!([]);
            }
            if let Some(a) = list["tools"].as_array_mut() {
                a.retain(|t| t["name"] != lifetime::TOOL);
                a.push(lifetime::tool_def(None));
            }
        }
        list
    }

    /// The initialize result as the client sees it.
    fn client_init(&self, init: &Value) -> Value {
        let mut init = with_list_changed(init.clone());
        if self.lifetime_tool() {
            let note = lifetime::instructions_note(lock(&self.spec).idle_timeout);
            let text = match init.get("instructions").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()) {
                Some(t) => format!("{t}\n\n{note}"),
                None => note,
            };
            init["instructions"] = json!(text);
            if init.pointer("/capabilities/tools").is_none() {
                init["capabilities"]["tools"] = json!({"listChanged": true});
            }
        }
        init
    }

    fn send_raw(&self, line: &[u8]) {
        let mut w = lock(&self.writer);
        if w.write_all(line).and_then(|_| w.flush()).is_err() {
            self.closed.store(true, Ordering::SeqCst);
        }
    }

    fn send(&self, v: &Value) {
        self.send_raw(&encode(v));
    }

    fn reply_error(&self, id: &Value, code: i64, message: &str) {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}));
    }

    fn is_live(&self) -> bool {
        if let Some(l) = lock(&self.link).as_ref() {
            return l.is_live();
        }
        lock(&self.live).is_some()
    }

    fn status_json(&self) -> Value {
        let spec = lock(&self.spec).clone();
        let shared = lock(&self.link).as_ref().map(Link::status_json);
        let starting = lock(&self.starting).is_some();
        let params = lock(&self.init_params).clone();
        let failure = params.and_then(|p| self.d.cache.failure(&self.d.paths.cache_dir, &self.name, &spec, &p));
        let mut v = match (shared, lock(&self.live).as_ref()) {
            (Some(v), _) => v,
            (None, Some(l)) => server_status(l.server.pid(), l.last, l.in_flight.len()),
            (None, None) if starting => json!({"state": "starting"}),
            (None, None) => match failure {
                Some(f) => json!({"state": "failed", "error": f.error}),
                None => json!({"state": "sleeping"}),
            },
        };
        v["shared"] = json!(spec.shared);
        v["kind"] = json!(if self.adhoc { "run" } else { "connect" });
        v["name"] = json!(self.name);
        v["connected_secs"] = json!(self.started.elapsed().as_secs());
        v["idle_timeout_secs"] = json!(spec.idle_timeout.map(|d| d.as_secs()));
        v["kept_secs"] =
            json!(lock(&self.keep_until).and_then(|k| k.checked_duration_since(Instant::now())).map(|d| d.as_secs()));
        if self.adhoc {
            v["command"] = json!(std::iter::once(spec.command).chain(spec.args).collect::<Vec<_>>().join(" "));
        }
        v
    }

    /// The cached answers for the current spec, probing the server if they are stale.
    fn current(&self) -> Result<Value, String> {
        let params = lock(&self.init_params).clone().ok_or("not initialized")?;
        let spec = lock(&self.spec).clone();
        self.d.cache.load(&self.d.paths.cache_dir, &self.name, &spec, &params)
    }

    /// `current` for periodic checks, which leave a server that failed to start
    /// alone for a while. `None` while waiting.
    fn refresh(&self) -> Result<Option<Value>, String> {
        let params = lock(&self.init_params).clone().ok_or("not initialized")?;
        let spec = lock(&self.spec).clone();
        self.d.cache.refresh(&self.d.paths.cache_dir, &self.name, &spec, &params, self.d.update_check)
    }

    /// Re-read servers.json and the cache key; tell the client about lists that changed.
    /// `periodic`: no client asked, so a failed server may be left alone (see `refresh`).
    fn check_update(&self, periodic: bool) {
        if lock(&self.init_params).is_none() {
            return;
        }
        // The lifetime tool is added to tools/list here, not by the server, so a
        // change of `lifetime_tool` does not show in the cached lists.
        let offered = self.lifetime_tool();
        if !self.adhoc {
            match load_spec(&self.d.paths, &self.name, self.cwd.as_deref()) {
                Ok(spec) => {
                    // A shared server with other settings is another process: attach anew on the next call.
                    let mut link = lock(&self.link);
                    if link.as_ref().is_some_and(|l| !l.serves(&spec)) {
                        *link = None;
                    }
                    drop(link);
                    *lock(&self.spec) = spec
                }
                Err(e) => log!("{}: keeping the previous settings ({e})", self.name),
            }
        }
        let now = if periodic { self.refresh() } else { self.current().map(Some) };
        let now = match now {
            Ok(Some(c)) => c,
            Ok(None) => return,
            Err(e) => {
                log!("{}: update check failed: {e}", self.name);
                return;
            }
        };
        let mut served = lock(&self.served);
        let before = served.as_ref().map(|s| s["lists"].clone()).unwrap_or(Value::Null);
        let mut changed = Vec::new();
        for (method, _, _) in LIST_METHODS {
            if before.get(method) != now["lists"].get(method) {
                let n = list_changed_notification(method);
                if !changed.contains(&n) {
                    changed.push(n);
                }
            }
        }
        if offered != self.lifetime_tool() {
            let n = list_changed_notification("tools/list");
            if !changed.contains(&n) {
                changed.push(n);
            }
        }
        *served = Some(now);
        drop(served);
        for n in changed {
            log!("{}: lists changed, sending {n}", self.name);
            self.send(&json!({"jsonrpc": "2.0", "method": n}));
        }
    }

    /// Start the real server and run the handshake, on a thread of its own so
    /// the session goes on answering pings and sees its client leave. Then send
    /// the server what waited for it and start copying its output to the client.
    fn start(self: Arc<Self>) {
        let started = (|| {
            let params = lock(&self.init_params).clone().ok_or("not initialized")?;
            let spec = lock(&self.spec).clone();
            server::start(&self.name, &spec, &params, self.d.start_timeout, &self.abort)
        })();
        // Held until the server has what waited: lines read meanwhile go after those.
        let mut starting = lock(&self.starting);
        let queue = starting.take().unwrap_or_default();
        let (unsent, why) = match started {
            Ok((srv, out, _)) => {
                let mut live = lock(&self.live);
                if self.closed.load(Ordering::SeqCst) {
                    // The client left while it was starting.
                    drop(live);
                    drop(starting);
                    srv.finish();
                    return;
                }
                let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
                let l = live.insert(Live { server: srv, in_flight: HashSet::new(), last: Instant::now(), generation });
                let unsent: Vec<Vec<u8>> = queue
                    .into_iter()
                    .filter(|raw| !Self::pass(l, raw, serde_json::from_slice::<Value>(raw).ok().as_ref()))
                    .collect();
                drop(live);
                drop(starting);
                let me = Arc::clone(&self);
                thread::spawn(move || me.pump(out, generation));
                log!("{}: started the real server", self.name);
                (unsent, "the MCP server exited before answering".to_string())
            }
            Err(e) => {
                drop(starting);
                log!("{}: {e}", self.name);
                (queue, format!("mcp-lazy: {}: {e}", self.name))
            }
        };
        for raw in unsent {
            if let Ok(m) = serde_json::from_slice::<Value>(&raw)
                && let (Some(id), Some(_)) = (m.get("id"), m.get("method"))
            {
                self.reply_error(id, -32603, &why);
            }
        }
    }

    /// Keep a client line for the server that is starting, or pass it on if
    /// that start has just finished. Returns false when there is neither.
    fn hold(&self, raw: &[u8], msg: Option<&Value>) -> bool {
        let mut starting = lock(&self.starting);
        match starting.as_mut() {
            Some(queue) => {
                queue.push(raw.to_vec());
                true
            }
            None => self.forward(raw, msg),
        }
    }

    /// Server -> client. Tracks answered requests; when the server exits, fails
    /// whatever was still waiting so the client does not hang.
    fn pump(self: Arc<Self>, mut out: BufReader<ChildStdout>, generation: u64) {
        loop {
            let mut line = Vec::new();
            match out.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            if let Ok(mut m) = serde_json::from_slice::<Value>(&line) {
                let is_response = m.get("method").is_none() && (m.get("result").is_some() || m.get("error").is_some());
                if let (true, Some(id)) = (is_response, m.get("id").cloned()) {
                    if let Some(l) = lock(&self.live).as_mut().filter(|l| l.generation == generation) {
                        l.in_flight.remove(&id_key(&id));
                        l.last = Instant::now();
                    }
                    if lock(&self.list_ids).remove(&id_key(&id)) && m.get("result").is_some() {
                        m["result"] = self.with_lifetime_tool(m["result"].take());
                        line = encode(&m);
                    }
                }
            }
            if !line.ends_with(b"\n") {
                line.push(b'\n');
            }
            self.send_raw(&line);
        }
        let orphans = {
            let mut live = lock(&self.live);
            match live.as_ref() {
                Some(l) if l.generation == generation => {
                    let l = live.take().expect("checked above");
                    drop(live);
                    let ids = l.in_flight.clone();
                    let why = l.server.explain("the MCP server exited before answering");
                    l.server.finish();
                    log!("{}: the real server exited", self.name);
                    (ids, why)
                }
                _ => (HashSet::new(), String::new()),
            }
        };
        let (orphans, why) = orphans;
        for key in orphans {
            if let Ok(id) = serde_json::from_str::<Value>(&key) {
                self.reply_error(&id, -32603, &format!("mcp-lazy: {}: {why}", self.name));
            }
        }
    }

    /// Stops idle real servers and looks for updates while the server is down.
    fn watch(self: Arc<Self>) {
        let mut last_update_check = Instant::now();
        while !self.closed.load(Ordering::SeqCst) {
            let idle = lock(&self.spec).idle_timeout;
            let step = idle.unwrap_or(Duration::MAX).min(Duration::from_secs(5)).max(Duration::from_millis(200));
            thread::sleep(step.min(self.d.update_check.max(Duration::from_millis(200))));
            if let Some(timeout) = idle {
                let kept = lock(&self.keep_until).is_some_and(|k| Instant::now() < k);
                let stopped = {
                    let mut live = lock(&self.live);
                    match live.as_ref() {
                        Some(l) if !kept && l.in_flight.is_empty() && l.last.elapsed() >= timeout => live.take(),
                        _ => None,
                    }
                };
                if let Some(l) = stopped {
                    log!("{}: stopping the real server after {}s idle", self.name, timeout.as_secs());
                    l.server.finish();
                }
            }
            if last_update_check.elapsed() >= self.d.update_check && self.may_update() {
                last_update_check = Instant::now();
                self.check_update(true);
            }
        }
    }

    /// Forward one client line to the live server. Returns false when there is none (or it died).
    fn forward(&self, raw: &[u8], msg: Option<&Value>) -> bool {
        if self.is_shared() {
            let link = lock(&self.link);
            let Some(l) = link.as_ref().filter(|l| l.is_live()) else { return false };
            let Some(m) = msg else { return true };
            if let Err(e) = l.send(m.clone(), false)
                && let (Some(id), Some(_)) = (m.get("id"), m.get("method"))
            {
                self.reply_error(id, -32603, &format!("mcp-lazy: {}: {e}", self.name));
            }
            return true;
        }
        let mut live = lock(&self.live);
        let Some(l) = live.as_mut() else { return false };
        Self::pass(l, raw, msg)
    }

    /// Write one client line to a live server, tracking the request it carries.
    /// Returns false when the server did not take it.
    fn pass(l: &mut Live, raw: &[u8], msg: Option<&Value>) -> bool {
        if let Some(m) = msg {
            match (m.get("method").and_then(Value::as_str), m.get("id")) {
                (Some("notifications/cancelled"), _) => {
                    if let Some(id) = m.pointer("/params/requestId") {
                        l.in_flight.remove(&id_key(id));
                    }
                }
                (Some(_), Some(id)) => {
                    l.in_flight.insert(id_key(id));
                }
                _ => {}
            }
        }
        l.last = Instant::now();
        if l.server.write_raw(raw).is_ok() {
            return true;
        }
        if let Some(id) = msg.and_then(|m| m.get("id").filter(|_| m.get("method").is_some())) {
            l.in_flight.remove(&id_key(id));
        }
        false
    }

    fn run(self: &Arc<Self>, mut reader: BufReader<Stream>) {
        loop {
            let mut raw = Vec::new();
            match reader.read_until(b'\n', &mut raw) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            if raw.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let msg: Option<Value> = serde_json::from_slice(&raw).ok();
            if msg.as_ref().is_some_and(|m| self.lifetime_call(m)) {
                continue;
            }
            if let Some(m) = msg.as_ref().filter(|m| m["method"] == "tools/list" && self.lifetime_tool())
                && let Some(id) = m.get("id")
            {
                lock(&self.list_ids).insert(id_key(id));
            }
            if self.forward(&raw, msg.as_ref()) {
                continue;
            }
            let Some(msg) = msg else { continue };
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            let id = msg.get("id").cloned();

            if method == "initialize" {
                *lock(&self.init_params) = Some(msg.get("params").cloned().unwrap_or_else(|| json!({})));
                match self.current() {
                    Ok(c) => {
                        let init = self.client_init(&c["initialize"]);
                        self.send(&json!({"jsonrpc": "2.0", "id": id, "result": init}));
                        *lock(&self.served) = Some(c);
                    }
                    Err(e) => {
                        log!("{}: {e}", self.name);
                        if let Some(id) = &id {
                            self.reply_error(id, -32603, &format!("mcp-lazy: {}: {e}", self.name));
                        }
                    }
                }
                continue;
            }
            let Some(id) = id else {
                // A notification: dropped while the server is down, kept for one that is starting.
                self.hold(&raw, Some(&msg));
                continue;
            };
            if method == "ping" {
                self.send(&json!({"jsonrpc": "2.0", "id": id, "result": {}}));
                continue;
            }
            let first_page = msg.pointer("/params/cursor").is_none_or(Value::is_null);
            if LIST_METHODS.iter().any(|(m, _, _)| *m == method) && first_page {
                match self.current() {
                    Ok(c) => {
                        match (c["lists"].get(method), method == "tools/list" && self.lifetime_tool()) {
                            (list, true) => {
                                let list = self.with_lifetime_tool(list.cloned().unwrap_or_else(|| json!({})));
                                lock(&self.list_ids).remove(&id_key(&id));
                                self.send(&json!({"jsonrpc": "2.0", "id": id, "result": list}))
                            }
                            (Some(list), false) => self.send(&json!({"jsonrpc": "2.0", "id": id, "result": list})),
                            (None, false) => self.reply_error(&id, -32601, &format!("Method not found: {method}")),
                        }
                        *lock(&self.served) = Some(c);
                    }
                    Err(e) => self.reply_error(&id, -32603, &format!("mcp-lazy: {}: {e}", self.name)),
                }
                continue;
            }
            if lock(&self.init_params).is_none() {
                self.reply_error(&id, -32002, "Server not initialized");
                continue;
            }
            if method.is_empty() {
                continue; // a response to a server request, but the server is gone
            }
            // The server is starting already: this waits for it too.
            if self.hold(&raw, Some(&msg)) {
                continue;
            }
            // Pick up an update before starting, so the client hears about new tools.
            self.check_update(false);
            if self.is_shared() {
                if let Err(e) = self.shared_send(msg) {
                    log!("{}: {e}", self.name);
                    self.reply_error(&id, -32603, &format!("mcp-lazy: {}: {e}", self.name));
                }
                continue;
            }
            *lock(&self.starting) = Some(vec![raw]);
            let me = Arc::clone(self);
            thread::spawn(move || me.start());
        }
    }
}

/// First line of a `mcp-lazy status` connection.
pub(crate) const STATUS_HEADER: &str = "@status";
/// First line of a `mcp-lazy run` connection: `@run {json}`.
pub(crate) const RUN_HEADER: &str = "@run ";
/// First line of `mcp-lazy keep` / `stop`: `@control {"server", "action", "secs"}`.
pub(crate) const CONTROL_HEADER: &str = "@control ";
/// Second line of a `connect` connection, after the server name: `@session {"cwd"}`.
/// Optional: connectors older than it send the client's first message instead.
pub(crate) const SESSION_LINE: &str = "@session ";

/// `cwd` of a JSON header (`@session`, `@hub`).
fn header_cwd(json: &str) -> Option<String> {
    let v: Value = serde_json::from_str(json.trim()).ok()?;
    v.get("cwd")?.as_str().filter(|d| !d.is_empty()).map(String::from)
}

/// The directory a `SESSION_LINE` names, if the connector sent one. No client
/// message starts with `@`, so the first byte tells.
fn session_cwd(reader: &mut BufReader<Stream>) -> Option<String> {
    if reader.fill_buf().ok()?.first() != Some(&b'@') {
        return None;
    }
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    header_cwd(line.strip_prefix(SESSION_LINE)?)
}

fn control_request(d: &Daemon, req: &str) -> Value {
    let parsed: Result<(String, Action), String> = (|| {
        let v: Value = serde_json::from_str(req).map_err(|e| format!("bad request: {e}"))?;
        let server = v["server"].as_str().ok_or("`server` is required")?.to_string();
        let action = match v["action"].as_str() {
            Some("keep") => Action::Extend(Duration::from_secs(v["secs"].as_u64().unwrap_or(0))),
            Some("stop") => Action::Stop,
            Some("status") => Action::Status,
            _ => return Err("`action` must be keep, stop or status".into()),
        };
        Ok((server, action))
    })();
    match parsed {
        Ok((server, action)) => {
            let results: Vec<Value> = d
                .control(&server, &action)
                .into_iter()
                .map(|r| match r {
                    Ok(t) => json!({"ok": true, "text": t}),
                    Err(e) => json!({"ok": false, "text": e}),
                })
                .collect();
            json!({"server": server, "results": results})
        }
        Err(e) => json!({"error": e}),
    }
}

/// A connection we cannot serve: answer its first request with the reason, so
/// the client shows it instead of a bare "connection closed".
fn reject(mut reader: BufReader<Stream>, mut writer: Stream, name: &str, why: &str) -> Result<(), String> {
    log!("{name}: {why}");
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line).map(|n| n > 0).unwrap_or(false) {
        if let Ok(m) = serde_json::from_slice::<Value>(&line)
            && let (Some(id), Some(_)) = (m.get("id"), m.get("method"))
        {
            let msg = format!("mcp-lazy: {name}: {}", server::explain(why, &[]));
            let _ = writer
                .write_all(&encode(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": msg}})));
            break;
        }
        line.clear();
    }
    Ok(())
}

/// `@run {"command", "args", "cwd", "idle_timeout", "env"}`: `env` is the
/// client's whole environment, used as the base (not part of the cache key).
fn adhoc_spec(json: &str) -> Result<(String, Spec), String> {
    let v: Value = serde_json::from_str(json).map_err(|e| format!("bad run request: {e}"))?;
    let mut base = BTreeMap::new();
    if let Some(env) = v.get("env").and_then(Value::as_object) {
        for (k, val) in env {
            if let Some(val) = val.as_str() {
                base.insert(k.clone(), val.to_string());
            }
        }
    }
    let mut spec_json = v.clone();
    if let Some(o) = spec_json.as_object_mut() {
        o.remove("env");
    }
    // The client already resolved these: nothing is expanded.
    let mut spec = Spec::from_json_literal(&spec_json)?;
    spec.base_env = Some(base);
    // Its environment is the client's own: never mix it with another client's.
    spec.shared = false;
    let mut h = DefaultHasher::new();
    (&spec.command, &spec.args, &spec.cwd).hash(&mut h);
    let stem: String = std::path::Path::new(&spec.command)
        .file_name()
        .map(|f| f.to_string_lossy().to_string())
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .take(24)
        .collect();
    Ok((format!("run-{stem}-{:08x}", h.finish() as u32), spec))
}

fn handle(conn: Pending, d: Arc<Daemon>) {
    let result = (|| -> Result<(), String> {
        let conn = conn.open()?;
        let mut writer = conn.try_clone().map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(conn);
        let mut name = String::new();
        reader.read_line(&mut name).map_err(|e| e.to_string())?;
        if name.trim_end() == STATUS_HEADER {
            let mut w = writer;
            let _ = w.write_all(&encode(&d.status()));
            return Ok(());
        }
        if let Some(req) = name.strip_prefix(CONTROL_HEADER) {
            let mut w = writer;
            let _ = w.write_all(&encode(&control_request(&d, req.trim_end())));
            return Ok(());
        }
        if let Some(selection) = name.strip_prefix(hub::HEADER) {
            let cwd = header_cwd(selection);
            let selection = hub::Selection::from_header(selection)?;
            hub::serve(Arc::clone(&d), selection, cwd, reader, writer);
            return Ok(());
        }
        if name.trim().is_empty() {
            return Ok(()); // closed without asking for anything (such as the retire wake-up)
        }
        if name.trim() == RETIRE {
            log!("asked to retire: no new connections; finishing the open ones");
            RETIRING.store(true, Ordering::SeqCst);
            let _ = writer.write_all(b"ok\n");
            // Wake the accept loop so it sees the flag.
            let _ = transport::connect(&d.paths);
            return Ok(());
        }
        let mut cwd = None;
        let (name, spec, adhoc) = if let Some(json) = name.strip_prefix(RUN_HEADER) {
            match adhoc_spec(json.trim_end()) {
                Ok((name, spec)) => (name, spec, true),
                Err(e) => return reject(reader, writer, "run", &e),
            }
        } else {
            let name = name.trim().to_string();
            if !valid_name(&name) {
                return reject(reader, writer, &name, "invalid server name");
            }
            cwd = session_cwd(&mut reader);
            match load_spec(&d.paths, &name, cwd.as_deref()) {
                Ok(spec) => (name, spec, false),
                Err(e) => return reject(reader, writer, &name, &e),
            }
        };
        let again = writer.try_clone().map_err(|e| e.to_string())?;
        let session = Arc::new(Session {
            d: Arc::clone(&d),
            name,
            adhoc,
            cwd,
            started: Instant::now(),
            spec: Mutex::new(spec),
            writer: Mutex::new(writer),
            conn: again,
            live: Mutex::new(None),
            init_params: Mutex::new(None),
            served: Mutex::new(None),
            closed: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            keep_until: Mutex::new(None),
            list_ids: Mutex::new(HashSet::new()),
            link: Mutex::new(None),
            starting: Mutex::new(None),
            abort: server::Abort::default(),
        });
        {
            let s = Arc::clone(&session);
            thread::spawn(move || s.watch());
        }
        let weak: Weak<dyn Control> = Arc::downgrade(&session) as Weak<dyn Control>;
        let reg = d.register(weak);
        session.run(reader);
        d.unregister(reg);
        session.closed.store(true, Ordering::SeqCst);
        // A server that is still starting has nobody left to start for.
        session.abort.cancel();
        let _ = session.conn.shutdown(Shutdown::Both);
        drop(lock(&session.link).take());
        if let Some(l) = lock(&session.live).take() {
            l.server.finish();
        }
        Ok(())
    })();
    if let Err(e) = result {
        log!("{e}");
    }
    let mut a = lock(&d.active);
    a.0 -= 1;
    a.1 = Instant::now();
}

/// Moves new stdio servers of the clients named in settings.json to mcp-lazy,
/// whenever their config file changes.
fn auto_import_loop(d: &Daemon) {
    let every = env_secs("MCP_LAZY_AUTO_IMPORT_CHECK", 15).max(Duration::from_secs(1));
    let mut seen: BTreeMap<&'static str, Option<(std::time::SystemTime, u64)>> = BTreeMap::new();
    let stamp = import::stamp;
    loop {
        let settings = import::load_settings(&d.paths);
        for client in settings.auto_import {
            let Ok(path) = client.default_path() else { continue };
            let now = stamp(&path);
            if now.is_none() || seen.get(client.name()) == Some(&now) {
                continue;
            }
            let opts =
                import::Options { write: true, only: None, except: settings.except.clone(), file: None, quiet: true };
            match import::import(client, &opts) {
                Ok(r) if !r.moved.is_empty() => log!(
                    "auto-import: {}: moved {} to mcp-lazy (backup: {})",
                    client.name(),
                    r.moved.join(", "),
                    r.backup.map(|b| b.display().to_string()).unwrap_or_default()
                ),
                Ok(_) => {}
                Err(e) => log!("auto-import: {}: {e}", client.name()),
            }
            seen.insert(client.name(), stamp(&path));
        }
        thread::sleep(every);
    }
}

/// Leave the directory of the client that started the daemon: it would stay busy
/// while the daemon runs, and every server without `cwd` would inherit it.
/// Sessions say where their servers start (`Spec::session_cwd`); shared ones start here.
fn leave_start_dir() {
    let at_home = crate::paths::home().is_ok_and(|h| std::env::set_current_dir(h).is_ok());
    if !at_home {
        let _ = std::env::set_current_dir("/");
    }
}

pub fn run() -> Result<(), String> {
    let paths = Paths::new()?;
    leave_start_dir();
    let runtime = paths.runtime_dir();
    if fs::symlink_metadata(&runtime).is_err() {
        let mut b = fs::DirBuilder::new();
        b.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        b.create(&runtime).map_err(|e| e.to_string())?;
    }
    // Also when it was there already: another user may have made it first.
    crate::paths::check_private_dir(&runtime).map_err(|e| e.to_string())?;
    crate::paths::private_dir(&paths.cache_dir).map_err(|e| e.to_string())?;

    let lockfile = crate::paths::open_private(&paths.lock, OpenOptions::new().create(true).truncate(false).write(true))
        .map_err(|e| format!("{}: {e}", paths.lock.display()))?;
    match lockfile.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(()), // another daemon is running
        Err(fs::TryLockError::Error(e)) => return Err(format!("{}: {e}", paths.lock.display())),
    }
    // Started in the background by a connector: the log file is ours to rotate.
    if std::env::var_os("MCP_LAZY_LOG_OWN").is_some() {
        crate::log::own_file(&paths.log);
    }
    let listener = Listener::bind(&paths)?;
    log!("listening on {} (servers: {})", listener.describe(&paths), paths.config.display());

    let idle = env_secs("MCP_LAZY_DAEMON_IDLE", DEFAULT_DAEMON_IDLE_SECS);
    let start_timeout = env_secs("MCP_LAZY_START_TIMEOUT", DEFAULT_START_TIMEOUT_SECS).max(Duration::from_secs(1));
    let d = Arc::new(Daemon {
        paths,
        cache: Cache::default(),
        active: Mutex::new((0, Instant::now())),
        update_check: env_secs("MCP_LAZY_UPDATE_CHECK", DEFAULT_UPDATE_CHECK_SECS),
        start_timeout,
        started: Instant::now(),
        sessions: Mutex::new(BTreeMap::new()),
        next_session: AtomicU64::new(1),
        shared: Pool::new(start_timeout),
    });

    {
        let d = Arc::clone(&d);
        thread::spawn(move || {
            loop {
                thread::sleep(idle.min(Duration::from_secs(30)).max(Duration::from_millis(200)));
                let a = lock(&d.active);
                if a.0 == 0 && a.1.elapsed() >= idle {
                    // Once retired, the endpoint may already be a newer daemon's.
                    if !RETIRING.load(Ordering::SeqCst) {
                        transport::remove_endpoint(&d.paths);
                    }
                    log!("no connections for {}s, exiting", idle.as_secs());
                    std::process::exit(0);
                }
            }
        });
    }

    {
        let d = Arc::clone(&d);
        thread::spawn(move || auto_import_loop(&d));
    }

    loop {
        match listener.accept() {
            Ok(c) => {
                let mut a = lock(&d.active);
                a.0 += 1;
                a.1 = Instant::now();
                drop(a);
                let d = Arc::clone(&d);
                thread::spawn(move || handle(c, d));
            }
            Err(e) => log!("accept: {e}"),
        }
        if RETIRING.load(Ordering::SeqCst) {
            break;
        }
    }
    // Retired. The lock is still ours, so the endpoint is too: remove it, then
    // let the next `connect` start a new daemon while these sessions finish.
    transport::remove_endpoint(&d.paths);
    drop(listener);
    drop(lockfile);
    loop {
        if lock(&d.active).0 == 0 {
            log!("retired; the last session ended, exiting");
            std::process::exit(0);
        }
        thread::sleep(Duration::from_millis(200));
    }
}
