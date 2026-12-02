//! The shared daemon: one per user, serving every `mcp-lazy connect` of every client.
//!
//! Per connection, while the real server is not running:
//!   * `initialize`, `tools/list`, `prompts/list`, `resources/list` and
//!     `resources/templates/list` are answered from the cache;
//!   * `ping` is answered here; notifications are dropped.
//!
//! The first other request starts the connection's own real server, repeats the
//! client's `initialize` to it, and from then on bytes pass through unchanged.
//! After `idle_timeout` with no traffic and no request in flight the real
//! server is stopped; the next request starts it again.
//!
//! Updates: every `UPDATE_CHECK` the session re-reads its entry in servers.json
//! and the cache key (executable, key_files). When the lists changed and the
//! real server is not running, the client gets `notifications/*/list_changed`.
//! A running server is never interrupted; the new version starts after it idles out.

use crate::cache::{valid_name, Cache, LIST_METHODS};
use crate::hub;
use crate::log::log;
use crate::paths::Paths;
use crate::server::{self, encode, Server, Spec};
use crate::transport::{self, Listener, Pending, Stream};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::process::ChildStdout;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_DAEMON_IDLE_SECS: u64 = 600;
const DEFAULT_UPDATE_CHECK_SECS: u64 = 30;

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

fn load_spec(paths: &Paths, name: &str) -> Result<Spec, String> {
    let all = load_all(paths)?;
    let v = all.get(name).ok_or_else(|| format!("no server named {name:?} in {}", paths.config.display()))?;
    Spec::from_json(v)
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
}

struct Session {
    d: Arc<Daemon>,
    name: String,
    spec: Mutex<Spec>,
    writer: Mutex<Stream>,
    live: Mutex<Option<Live>>,
    /// The client's `initialize` params, repeated to every real server start.
    init_params: Mutex<Option<Value>>,
    /// The lists the client was last given (or told about).
    served: Mutex<Option<Value>>,
    closed: AtomicBool,
    generation: AtomicU64,
}

impl Session {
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
        lock(&self.live).is_some()
    }

    /// The cached answers for the current spec, probing the server if they are stale.
    fn current(&self) -> Result<Value, String> {
        let params = lock(&self.init_params).clone().ok_or("not initialized")?;
        let spec = lock(&self.spec).clone();
        self.d.cache.load(&self.d.paths.cache_dir, &self.name, &spec, &params)
    }

    /// Re-read servers.json and the cache key; tell the client about lists that changed.
    fn check_update(&self) {
        if lock(&self.init_params).is_none() {
            return;
        }
        match load_spec(&self.d.paths, &self.name) {
            Ok(spec) => *lock(&self.spec) = spec,
            Err(e) => log!("{}: keeping the previous settings ({e})", self.name),
        }
        let now = match self.current() {
            Ok(c) => c,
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
        *served = Some(now);
        drop(served);
        for n in changed {
            log!("{}: lists changed, sending {n}", self.name);
            self.send(&json!({"jsonrpc": "2.0", "method": n}));
        }
    }

    /// Start the real server, run the handshake, and start copying its output to the client.
    fn start(self: &Arc<Self>) -> Result<(), String> {
        let params = lock(&self.init_params).clone().ok_or("not initialized")?;
        let spec = lock(&self.spec).clone();
        let (mut srv, mut out) = server::spawn(&spec).map_err(|e| format!("cannot start `{}`: {e}", spec.command))?;
        if let Err(e) = server::handshake(&mut srv, &mut out, &params) {
            srv.finish();
            return Err(e);
        }
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        *lock(&self.live) = Some(Live { server: srv, in_flight: HashSet::new(), last: Instant::now(), generation });
        let me = Arc::clone(self);
        thread::spawn(move || me.pump(out, generation));
        log!("{}: started the real server", self.name);
        Ok(())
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
            if let Ok(m) = serde_json::from_slice::<Value>(&line) {
                let is_response = m.get("method").is_none() && (m.get("result").is_some() || m.get("error").is_some());
                if let (true, Some(id)) = (is_response, m.get("id")) {
                    if let Some(l) = lock(&self.live).as_mut().filter(|l| l.generation == generation) {
                        l.in_flight.remove(&id_key(id));
                        l.last = Instant::now();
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
                    l.server.finish();
                    log!("{}: the real server exited", self.name);
                    ids
                }
                _ => HashSet::new(),
            }
        };
        for key in orphans {
            if let Ok(id) = serde_json::from_str::<Value>(&key) {
                self.reply_error(&id, -32603, "the MCP server exited before answering");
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
                let stopped = {
                    let mut live = lock(&self.live);
                    match live.as_ref() {
                        Some(l) if l.in_flight.is_empty() && l.last.elapsed() >= timeout => live.take(),
                        _ => None,
                    }
                };
                if let Some(l) = stopped {
                    log!("{}: stopping the real server after {}s idle", self.name, timeout.as_secs());
                    l.server.finish();
                }
            }
            if last_update_check.elapsed() >= self.d.update_check && !self.is_live() {
                last_update_check = Instant::now();
                self.check_update();
            }
        }
    }

    /// Forward one client line to the live server. Returns false when there is none (or it died).
    fn forward(&self, raw: &[u8], msg: Option<&Value>) -> bool {
        let mut live = lock(&self.live);
        let Some(l) = live.as_mut() else { return false };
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
                        let init = with_list_changed(c["initialize"].clone());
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
            let Some(id) = id else { continue }; // notifications while the server is down
            if method == "ping" {
                self.send(&json!({"jsonrpc": "2.0", "id": id, "result": {}}));
                continue;
            }
            let first_page = msg.pointer("/params/cursor").is_none_or(Value::is_null);
            if LIST_METHODS.iter().any(|(m, _, _)| *m == method) && first_page {
                match self.current() {
                    Ok(c) => {
                        match c["lists"].get(method) {
                            Some(list) => self.send(&json!({"jsonrpc": "2.0", "id": id, "result": list})),
                            None => self.reply_error(&id, -32601, &format!("Method not found: {method}")),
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
            // Pick up an update before starting, so the client hears about new tools.
            self.check_update();
            match self.start() {
                Ok(()) => {
                    if !self.forward(&raw, Some(&msg)) {
                        self.reply_error(&id, -32603, "the MCP server exited before answering");
                    }
                }
                Err(e) => {
                    log!("{}: {e}", self.name);
                    self.reply_error(&id, -32603, &format!("mcp-lazy: {}: {e}", self.name));
                }
            }
        }
    }
}

fn handle(conn: Pending, d: Arc<Daemon>) {
    let result = (|| -> Result<(), String> {
        let conn = conn.open()?;
        let mut writer = conn.try_clone().map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(conn);
        let mut name = String::new();
        reader.read_line(&mut name).map_err(|e| e.to_string())?;
        if let Some(selection) = name.strip_prefix(hub::HEADER) {
            let selection = hub::Selection::from_header(selection)?;
            hub::serve(Arc::clone(&d), selection, reader, writer);
            return Ok(());
        }
        let name = name.trim().to_string();
        if name.is_empty() {
            return Ok(()); // closed without asking for anything (such as the wake-up below)
        }
        if name == RETIRE {
            log!("asked to retire: no new connections; finishing the open ones");
            RETIRING.store(true, Ordering::SeqCst);
            let _ = writer.write_all(b"ok\n");
            // Wake the accept loop so it sees the flag.
            let _ = transport::connect(&d.paths);
            return Ok(());
        }
        if !valid_name(&name) {
            return Err(format!("invalid server name {name:?}"));
        }
        let spec = load_spec(&d.paths, &name).map_err(|e| format!("{name}: {e}"))?;
        let session = Arc::new(Session {
            d: Arc::clone(&d),
            name,
            spec: Mutex::new(spec),
            writer: Mutex::new(writer),
            live: Mutex::new(None),
            init_params: Mutex::new(None),
            served: Mutex::new(None),
            closed: AtomicBool::new(false),
            generation: AtomicU64::new(0),
        });
        {
            let s = Arc::clone(&session);
            thread::spawn(move || s.watch());
        }
        session.run(reader);
        session.closed.store(true, Ordering::SeqCst);
        let _ = lock(&session.writer).shutdown(Shutdown::Both);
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

pub fn run() -> Result<(), String> {
    let paths = Paths::new()?;
    let runtime = paths.runtime_dir();
    if !runtime.exists() {
        let mut b = fs::DirBuilder::new();
        b.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        b.create(&runtime).map_err(|e| e.to_string())?;
    }
    fs::create_dir_all(&paths.cache_dir).map_err(|e| e.to_string())?;

    let lockfile = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&paths.lock)
        .map_err(|e| format!("{}: {e}", paths.lock.display()))?;
    match lockfile.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(()), // another daemon is running
        Err(fs::TryLockError::Error(e)) => return Err(format!("{}: {e}", paths.lock.display())),
    }
    let listener = Listener::bind(&paths)?;
    log!("listening on {} (servers: {})", listener.describe(&paths), paths.config.display());

    let idle = env_secs("MCP_LAZY_DAEMON_IDLE", DEFAULT_DAEMON_IDLE_SECS);
    let d = Arc::new(Daemon {
        paths,
        cache: Cache::default(),
        active: Mutex::new((0, Instant::now())),
        update_check: env_secs("MCP_LAZY_UPDATE_CHECK", DEFAULT_UPDATE_CHECK_SECS),
    });

    {
        let d = Arc::clone(&d);
        thread::spawn(move || loop {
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
        });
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
