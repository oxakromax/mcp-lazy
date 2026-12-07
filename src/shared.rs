//! Shared servers: `"shared": true` in servers.json.
//!
//! Normally every session gets its own real server. A shared server runs once
//! for all the sessions (`connect` and `hub` alike) that use it with the same
//! settings and protocol version. Meant for servers that keep no state between
//! calls, such as wrappers around a web API.
//!
//! * Request ids are rewritten to `mcp-lazy-s<client>-<n>` on the way in and
//!   restored on the way out, so two sessions may use the same ids. Progress
//!   tokens and `notifications/cancelled` are mapped the same way.
//! * Requests the server makes to a client (`sampling/createMessage`,
//!   `roots/list`, `elicitation/create`) go to a session that supports them:
//!   the one with the most recent call in progress, else the one that called
//!   last. The server's own `ping` is answered here.
//! * `notifications/resources/updated` goes to the sessions subscribed to that
//!   resource; other notifications (list changes, log messages) go to all.
//!   A process started again is told the subscriptions of the one before.
//! * The server is started with the `initialize` params of the session that
//!   started it, announcing the client capabilities of every attached session.
//! * It stops after `idle_timeout` without traffic from any session, or when
//!   the last session leaves.
//! * What it sends a session waits in that session's own queue, written by the
//!   session's own thread. A session with too much waiting is not reading: it
//!   is disconnected, so it never holds up the others.

use crate::daemon::{id_key, lock, server_status};
use crate::lifetime::{self, Action};
use crate::log::log;
use crate::server::{self, Server, Spec, encode};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufRead, BufReader};
use std::process::ChildStdout;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

/// Where a shared server's messages for one session go.
pub(crate) trait Sink: Send + Sync {
    /// A message for this session, carrying the session's own ids.
    fn receive(&self, msg: Value);
    /// Close the session's connection: it does not read what it is sent.
    fn disconnect(&self);
}

/// How much may wait for one session before it is taken for stuck, in MiB.
const DEFAULT_QUEUE_MB: usize = 32;

fn queue_max() -> usize {
    static MAX: OnceLock<usize> = OnceLock::new();
    *MAX.get_or_init(|| {
        let mb = std::env::var("MCP_LAZY_SHARED_QUEUE_MB").ok().and_then(|v| v.parse().ok());
        mb.unwrap_or(DEFAULT_QUEUE_MB).max(1).saturating_mul(1 << 20)
    })
}

/// About how much memory a message takes while it waits.
fn weight(v: &Value) -> usize {
    const NODE: usize = 32;
    NODE + match v {
        Value::String(s) => s.len(),
        Value::Array(a) => a.iter().map(weight).sum(),
        Value::Object(o) => o.iter().map(|(k, v)| k.len() + weight(v)).sum(),
        _ => 0,
    }
}

#[derive(Default)]
struct Queue {
    items: VecDeque<(Value, usize)>,
    bytes: usize,
    /// Takes no more messages; its writer ends once it is empty.
    closed: bool,
    /// The writer is handing one over.
    busy: bool,
}

/// The shared server's messages for one session, in order, until the
/// session's writer thread has handed them over.
struct Outbox {
    cid: u64,
    shared: Weak<Shared>,
    sink: Weak<dyn Sink>,
    q: Mutex<Queue>,
    ready: Condvar,
}

impl Outbox {
    /// Start a session's queue and its writer. `keep` is held until the writer ends.
    fn start(cid: u64, shared: Weak<Shared>, sink: Weak<dyn Sink>, keep: Option<Arc<dyn Sink>>) -> Arc<Outbox> {
        let out = Arc::new(Outbox { cid, shared, sink, q: Mutex::default(), ready: Condvar::new() });
        let o = Arc::clone(&out);
        thread::spawn(move || o.drain(keep));
        out
    }

    /// Queue a message. False when more than `max` bytes would wait behind
    /// others: the queue is then emptied and closed.
    fn push(&self, msg: Value, max: usize) -> bool {
        let size = weight(&msg);
        let mut q = lock(&self.q);
        if q.closed {
            return true;
        }
        // One message, however large, is not a session falling behind.
        if !q.items.is_empty() && q.bytes.saturating_add(size) > max {
            *q = Queue { closed: true, ..Queue::default() };
            drop(q);
            self.ready.notify_all();
            return false;
        }
        q.bytes += size;
        q.items.push_back((msg, size));
        drop(q);
        self.ready.notify_all();
        true
    }

    fn close(&self) {
        lock(&self.q).closed = true;
        self.ready.notify_all();
    }

    /// Messages the session has not been handed yet.
    fn waiting(&self) -> usize {
        let q = lock(&self.q);
        q.items.len() + usize::from(q.busy)
    }

    /// The session's writer: the only place that may block on a slow client.
    fn drain(&self, _keep: Option<Arc<dyn Sink>>) {
        loop {
            let msg = {
                let mut q = lock(&self.q);
                q.busy = false;
                loop {
                    if let Some((m, size)) = q.items.pop_front() {
                        q.bytes = q.bytes.saturating_sub(size);
                        q.busy = true;
                        break m;
                    }
                    if q.closed {
                        return;
                    }
                    q = self.ready.wait(q).unwrap_or_else(|p| p.into_inner());
                }
            };
            let Some(s) = self.sink.upgrade() else { return };
            s.receive(msg);
        }
    }
}

type Map = Arc<Mutex<HashMap<String, Arc<Shared>>>>;

/// The daemon's shared servers.
pub(crate) struct Pool {
    map: Map,
    /// How long a server gets to answer `initialize`.
    start_timeout: Duration,
}

/// The capabilities a client may have that let a server ask it something.
const CLIENT_CAPS: [&str; 3] = ["roots", "sampling", "elicitation"];

/// The capability a client needs to answer a server's request.
fn needed_cap(method: &str) -> Option<&'static str> {
    match method {
        "sampling/createMessage" => Some("sampling"),
        "roots/list" => Some("roots"),
        "elicitation/create" => Some("elicitation"),
        _ => None,
    }
}

impl Pool {
    pub(crate) fn new(start_timeout: Duration) -> Pool {
        Pool { map: Map::default(), start_timeout }
    }

    /// Attach a session to the shared server for `name` with these settings
    /// (started on the first request). Dropping the link detaches it.
    pub(crate) fn link(
        &self,
        name: &str,
        spec: &Spec,
        init_params: &Value,
        sink: Weak<dyn Sink>,
        keep: Option<Arc<dyn Sink>>,
    ) -> Link {
        let mut h = DefaultHasher::new();
        name.hash(&mut h);
        format!("{spec:?}").hash(&mut h);
        init_params.get("protocolVersion").map(Value::to_string).hash(&mut h);
        let key = format!("{name}-{:016x}", h.finish());
        let caps = init_params.get("capabilities").cloned().unwrap_or_else(|| json!({}));
        let client = |cid, shared: &Arc<Shared>| Client {
            sink: Outbox::start(cid, Arc::downgrade(shared), sink, keep),
            caps,
            last_sent: None,
            subs: HashSet::new(),
        };
        // Attached under the pool's lock, so a server whose last session is
        // leaving right now is not picked up.
        let mut map = lock(&self.map);
        if let Some(s) = map.get(&key) {
            let mut st = lock(&s.st);
            if !s.done.load(Ordering::SeqCst) {
                let cid = s.next.fetch_add(1, Ordering::SeqCst);
                st.clients.insert(cid, client(cid, s));
                drop(st);
                return Link { shared: Arc::clone(s), cid };
            }
        }
        let shared = Arc::new(Shared {
            key: key.clone(),
            name: name.to_string(),
            spec: spec.clone(),
            init_params: init_params.clone(),
            pool: Arc::clone(&self.map),
            start_timeout: self.start_timeout,
            abort: server::Abort::default(),
            st: Mutex::new(St::default()),
            next: AtomicU64::new(1),
            generation: AtomicU64::new(0),
            done: AtomicBool::new(false),
        });
        let cid = shared.next.fetch_add(1, Ordering::SeqCst);
        lock(&shared.st).clients.insert(cid, client(cid, &shared));
        map.insert(key, Arc::clone(&shared));
        drop(map);
        let w = Arc::downgrade(&shared);
        thread::spawn(move || watch(w));
        Link { shared, cid }
    }
}

struct Client {
    sink: Arc<Outbox>,
    caps: Value,
    last_sent: Option<Instant>,
    /// Resource URIs this session subscribed to.
    subs: HashSet<String>,
}

/// A request sent on a session's behalf and not answered yet.
struct Pending {
    cid: u64,
    id: Value,
    sent: Instant,
    /// The shared progress token it carried, if any.
    token: Option<String>,
}

struct Live {
    server: Server,
    generation: u64,
}

#[derive(Default)]
struct St {
    clients: BTreeMap<u64, Client>,
    live: Option<Live>,
    starting: bool,
    /// Lines waiting for the server to start.
    queue: Vec<Vec<u8>>,
    /// Shared request id -> who sent it.
    pending: HashMap<String, Pending>,
    /// Shared progress token -> (session, its own token).
    tokens: HashMap<String, (u64, Value)>,
    /// Id a session sees for a server request -> (session, the server's id).
    asks: HashMap<String, (u64, Value)>,
    keep_until: Option<Instant>,
    last: Option<Instant>,
}

pub(crate) struct Shared {
    key: String,
    name: String,
    spec: Spec,
    init_params: Value,
    pool: Map,
    start_timeout: Duration,
    /// Ends a start in progress when the last session leaves.
    abort: server::Abort,
    st: Mutex<St>,
    next: AtomicU64,
    generation: AtomicU64,
    /// The last session left; the watcher can go.
    done: AtomicBool,
}

/// Messages to hand to sessions once the state lock is released.
type Out = Vec<(Arc<Outbox>, Value)>;

/// Queue each message for its session. Never waits for a session: one with
/// too much waiting is disconnected and treated as gone.
fn deliver(out: Out) {
    for (to, msg) in out {
        if to.push(msg, queue_max()) {
            continue;
        }
        if let Some(s) = to.sink.upgrade() {
            s.disconnect();
        }
        if let Some(s) = to.shared.upgrade() {
            log!("{}: disconnected a session that does not read: over {} MiB waited for it", s.name, queue_max() >> 20);
            s.detach(to.cid);
        }
    }
}

fn error(id: &Value, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": message}})
}

impl Shared {
    fn new_id(&self, kind: &str) -> String {
        format!("mcp-lazy-{kind}{}", self.next.fetch_add(1, Ordering::SeqCst))
    }

    fn sink(st: &St, cid: u64) -> Option<Arc<Outbox>> {
        st.clients.get(&cid).map(|c| c.sink.clone())
    }

    /// Start the server, send what was queued, and pump its output.
    fn start(self: Arc<Self>) {
        let mut params = self.init_params.clone();
        {
            // Announce what any attached session can answer; requests are routed to one that can.
            let st = lock(&self.st);
            let mut caps = params.get("capabilities").cloned().unwrap_or_else(|| json!({}));
            if !caps.is_object() {
                caps = json!({});
            }
            for c in st.clients.values() {
                for cap in CLIENT_CAPS {
                    if let Some(v) = c.caps.get(cap)
                        && caps.get(cap).is_none()
                    {
                        caps[cap] = v.clone();
                    }
                }
            }
            params["capabilities"] = caps;
        }
        match server::start(&self.name, &self.spec, &params, self.start_timeout, &self.abort) {
            Ok((mut srv, out, _)) => {
                let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
                let mut st = lock(&self.st);
                if self.done.load(Ordering::SeqCst) {
                    // Every session left while it was starting.
                    drop(st);
                    srv.finish();
                    return;
                }
                self.resubscribe(&st, &mut srv);
                for raw in std::mem::take(&mut st.queue) {
                    // A failed write shows up as the server's exit in the pump.
                    let _ = srv.write_raw(&raw);
                }
                st.live = Some(Live { server: srv, generation });
                st.starting = false;
                st.last = Some(Instant::now());
                let n = st.clients.len();
                drop(st);
                log!("{}: started the shared server ({n} session(s))", self.name);
                thread::spawn(move || self.pump(out, generation));
            }
            Err(e) => {
                log!("{}: {e}", self.name);
                let mut st = lock(&self.st);
                st.starting = false;
                st.queue.clear();
                st.tokens.clear();
                let msg = format!("mcp-lazy: {}: {e}", self.name);
                let out: Out = std::mem::take(&mut st.pending)
                    .into_values()
                    .filter_map(|p| Self::sink(&st, p.cid).map(|s| (s, error(&p.id, &msg))))
                    .collect();
                drop(st);
                deliver(out);
            }
        }
    }

    /// Subscribe a new process to every resource a session is subscribed to:
    /// it starts with none. Its answers have ids nobody waits for and are
    /// dropped. A resource that a queued request subscribes to is left to it.
    fn resubscribe(&self, st: &St, srv: &mut Server) {
        let queued: HashSet<String> = st
            .queue
            .iter()
            .filter_map(|raw| serde_json::from_slice::<Value>(raw).ok())
            .filter(|m| m["method"] == "resources/subscribe")
            .filter_map(|m| m.pointer("/params/uri").and_then(Value::as_str).map(String::from))
            .collect();
        let uris: BTreeSet<&String> =
            st.clients.values().flat_map(|c| &c.subs).filter(|u| !queued.contains(*u)).collect();
        for uri in uris {
            let id = self.new_id("shared-int-");
            let m = json!({"jsonrpc": "2.0", "id": id, "method": "resources/subscribe", "params": {"uri": uri}});
            // A failed write shows up as the server's exit in the pump.
            let _ = srv.write_raw(&encode(&m));
        }
    }

    /// Server -> sessions.
    fn pump(self: Arc<Self>, mut reader: BufReader<ChildStdout>, generation: u64) {
        loop {
            let mut line = Vec::new();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let Ok(m) = serde_json::from_slice::<Value>(&line) else { continue };
            let out = self.on_server_message(m);
            deliver(out);
        }
        let mut st = lock(&self.st);
        if !st.live.as_ref().is_some_and(|l| l.generation == generation) {
            return;
        }
        let l = st.live.take().expect("checked above");
        let pending = std::mem::take(&mut st.pending);
        st.tokens.clear();
        st.asks.clear();
        drop(st);
        let why = l.server.explain("the MCP server exited before answering");
        log!("{}: the shared server exited", self.name);
        l.server.finish();
        let st = lock(&self.st);
        let msg = format!("mcp-lazy: {}: {why}", self.name);
        let out: Out =
            pending.into_values().filter_map(|p| Self::sink(&st, p.cid).map(|s| (s, error(&p.id, &msg)))).collect();
        drop(st);
        deliver(out);
    }

    fn write(st: &mut St, msg: &Value) -> bool {
        match st.live.as_mut() {
            Some(l) => l.server.write_raw(&encode(msg)).is_ok(),
            None => false,
        }
    }

    /// Decide where one message from the server goes.
    fn on_server_message(&self, mut m: Value) -> Out {
        let mut st = lock(&self.st);
        let method = m.get("method").and_then(Value::as_str).map(String::from);
        match (method, m.get("id").cloned()) {
            (None, Some(id)) => {
                st.last = Some(Instant::now());
                let Some(p) = st.pending.remove(&id_key(&id)) else { return Vec::new() };
                if let Some(t) = &p.token {
                    st.tokens.remove(t);
                }
                m["id"] = p.id;
                Self::sink(&st, p.cid).map(|s| vec![(s, m)]).unwrap_or_default()
            }
            (Some(method), Some(id)) => {
                if method == "ping" {
                    Self::write(&mut st, &json!({"jsonrpc": "2.0", "id": id, "result": {}}));
                    return Vec::new();
                }
                let cap = needed_cap(&method);
                let can = |c: &Client| cap.is_none_or(|k| c.caps.get(k).is_some());
                // The session whose call is most likely the reason for this request.
                let busy = st
                    .pending
                    .values()
                    .filter(|p| st.clients.get(&p.cid).is_some_and(&can))
                    .max_by_key(|p| p.sent)
                    .map(|p| p.cid);
                let target = busy.or_else(|| {
                    st.clients.iter().filter(|(_, c)| can(c)).max_by_key(|(_, c)| c.last_sent).map(|(cid, _)| *cid)
                });
                let Some(cid) = target else {
                    let e = json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601,
                        "message": format!("mcp-lazy: no session of this shared server supports {method}")}});
                    Self::write(&mut st, &e);
                    return Vec::new();
                };
                let ours = Value::String(self.new_id("shared-req-"));
                st.asks.insert(id_key(&ours), (cid, id));
                m["id"] = ours;
                Self::sink(&st, cid).map(|s| vec![(s, m)]).unwrap_or_default()
            }
            (Some(method), None) => match method.as_str() {
                "notifications/progress" => {
                    let Some(t) = m.pointer("/params/progressToken").map(id_key) else { return Vec::new() };
                    let Some((cid, token)) = st.tokens.get(&t).cloned() else { return Vec::new() };
                    m["params"]["progressToken"] = token;
                    Self::sink(&st, cid).map(|s| vec![(s, m)]).unwrap_or_default()
                }
                "notifications/cancelled" => {
                    // The server gave up on one of its own requests to a session.
                    let Some(req) = m.pointer("/params/requestId").cloned() else { return Vec::new() };
                    let found = st.asks.iter().find(|(_, (_, orig))| *orig == req).map(|(k, v)| (k.clone(), v.0));
                    let Some((key, cid)) = found else { return Vec::new() };
                    st.asks.remove(&key);
                    if let Ok(ours) = serde_json::from_str::<Value>(&key) {
                        m["params"]["requestId"] = ours;
                    }
                    Self::sink(&st, cid).map(|s| vec![(s, m)]).unwrap_or_default()
                }
                "notifications/resources/updated" => {
                    let uri = m.pointer("/params/uri").and_then(Value::as_str).unwrap_or("");
                    let subscribed: Vec<_> =
                        st.clients.values().filter(|c| c.subs.contains(uri)).map(|c| c.sink.clone()).collect();
                    let to = if subscribed.is_empty() {
                        st.clients.values().map(|c| c.sink.clone()).collect()
                    } else {
                        subscribed
                    };
                    to.into_iter().map(|s| (s, m.clone())).collect()
                }
                _ => st.clients.values().map(|c| (c.sink.clone(), m.clone())).collect(),
            },
            (None, None) => Vec::new(),
        }
    }

    /// Detach a session. The last one to leave stops the server.
    fn detach(&self, cid: u64) {
        let mut st = lock(&self.st);
        let Some(client) = st.clients.remove(&cid) else { return };
        client.sink.close();
        let mine: Vec<String> = st.pending.iter().filter(|(_, p)| p.cid == cid).map(|(k, _)| k.clone()).collect();
        let mut to_server = Vec::new();
        for k in mine {
            if let Some(p) = st.pending.remove(&k) {
                if let Some(t) = p.token {
                    st.tokens.remove(&t);
                }
                if let Ok(id) = serde_json::from_str::<Value>(&k) {
                    to_server.push(json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                        "params": {"requestId": id, "reason": "the session left"}}));
                }
            }
        }
        let asked: Vec<String> = st.asks.iter().filter(|(_, (c, _))| *c == cid).map(|(k, _)| k.clone()).collect();
        for k in asked {
            if let Some((_, id)) = st.asks.remove(&k) {
                to_server.push(error(&id, "mcp-lazy: the session that was asked left"));
            }
        }
        for uri in client.subs {
            if !st.clients.values().any(|c| c.subs.contains(&uri)) {
                let id = self.new_id("shared-int-");
                to_server.push(
                    json!({"jsonrpc": "2.0", "id": id, "method": "resources/unsubscribe", "params": {"uri": uri}}),
                );
            }
        }
        if !st.clients.is_empty() {
            for m in &to_server {
                Self::write(&mut st, m);
            }
            return;
        }
        self.done.store(true, Ordering::SeqCst);
        let live = st.live.take();
        st.queue.clear();
        st.pending.clear();
        drop(st);
        // A server that is still starting has nobody left to start for.
        self.abort.cancel();
        {
            let mut map = lock(&self.pool);
            if map.get(&self.key).is_some_and(|s| std::ptr::eq(Arc::as_ptr(s), self)) {
                map.remove(&self.key);
            }
        }
        if let Some(l) = live {
            log!("{}: the last session left; stopping the shared server", self.name);
            thread::spawn(move || l.server.finish());
        }
    }
}

/// Stops the server when it has been idle long enough.
fn watch(w: Weak<Shared>) {
    loop {
        let Some(s) = w.upgrade() else { return };
        if s.done.load(Ordering::SeqCst) {
            return;
        }
        let idle = s.spec.idle_timeout;
        let step = idle.unwrap_or(Duration::MAX).min(Duration::from_secs(5)).max(Duration::from_millis(200));
        let stopped = {
            let mut st = lock(&s.st);
            let kept = st.keep_until.is_some_and(|k| Instant::now() < k);
            let quiet = st.last.is_none_or(|l| idle.is_some_and(|t| l.elapsed() >= t));
            if idle.is_some() && st.live.is_some() && st.pending.is_empty() && !kept && quiet {
                st.tokens.clear();
                st.asks.clear();
                st.live.take()
            } else {
                None
            }
        };
        if let Some(l) = stopped {
            log!("{}: stopping the shared server after {}s idle", s.name, idle.unwrap_or_default().as_secs());
            l.server.finish();
        }
        drop(s);
        thread::sleep(step);
    }
}

/// One session's attachment to a shared server.
pub(crate) struct Link {
    shared: Arc<Shared>,
    cid: u64,
}

impl Drop for Link {
    fn drop(&mut self) {
        self.shared.detach(self.cid);
    }
}

impl Link {
    pub(crate) fn is_live(&self) -> bool {
        let st = lock(&self.shared.st);
        st.live.is_some() || st.starting
    }

    /// This session's requests that have not been answered yet, and what the
    /// server sent it (their answers too) that still waits to be handed over.
    pub(crate) fn in_flight(&self) -> usize {
        let st = lock(&self.shared.st);
        let waiting = st.clients.get(&self.cid).map_or(0, |c| c.sink.waiting());
        st.pending.values().filter(|p| p.cid == self.cid).count() + waiting
    }

    /// Whether this link serves these settings.
    pub(crate) fn serves(&self, spec: &Spec) -> bool {
        self.shared.spec == *spec
    }

    /// Session -> server. A request starts the server when `start` is set;
    /// otherwise messages are dropped while it is down. Errs when a request
    /// cannot be sent.
    pub(crate) fn send(&self, mut msg: Value, start: bool) -> Result<(), String> {
        let s = &self.shared;
        let mut st = lock(&s.st);
        if !st.clients.contains_key(&self.cid) {
            // Disconnected for not reading (see `deliver`).
            return Err("the session was disconnected".to_string());
        }
        let method = msg.get("method").and_then(Value::as_str).map(String::from);
        let id = msg.get("id").cloned();
        let (Some(method), Some(id)) = (method.clone(), id.clone()) else {
            // A notification, or the session's answer to a server request.
            if st.live.is_none() {
                return Ok(());
            }
            match (method.as_deref(), id) {
                (Some("notifications/initialized"), _) => return Ok(()),
                (Some("notifications/cancelled"), _) => {
                    let Some(req) = msg.pointer("/params/requestId").cloned() else { return Ok(()) };
                    let found =
                        st.pending.iter().find(|(_, p)| p.cid == self.cid && p.id == req).map(|(k, _)| k.clone());
                    let Some(key) = found else { return Ok(()) };
                    if let Some(p) = st.pending.remove(&key)
                        && let Some(t) = p.token
                    {
                        st.tokens.remove(&t);
                    }
                    if let Ok(ours) = serde_json::from_str::<Value>(&key) {
                        msg["params"]["requestId"] = ours;
                    }
                }
                (None, Some(id)) => {
                    let Some((cid, orig)) = st.asks.remove(&id_key(&id)) else { return Ok(()) };
                    if cid != self.cid {
                        return Ok(());
                    }
                    msg["id"] = orig;
                }
                _ => {}
            }
            Shared::write(&mut st, &msg);
            return Ok(());
        };

        // Subscriptions are shared: the server hears the first subscribe and the last unsubscribe.
        // A process started later hears of those still held (`resubscribe`), so
        // while others hold one, an unsubscribe is answered here even with no process.
        if method == "resources/subscribe" || method == "resources/unsubscribe" {
            let uri = msg.pointer("/params/uri").and_then(Value::as_str).unwrap_or("").to_string();
            let others = st.clients.iter().any(|(c, cl)| *c != self.cid && cl.subs.contains(&uri));
            if let Some(c) = st.clients.get_mut(&self.cid) {
                if method == "resources/subscribe" {
                    c.subs.insert(uri);
                } else {
                    c.subs.remove(&uri);
                }
            }
            if others && (st.live.is_some() || method == "resources/unsubscribe") {
                let sink = Shared::sink(&st, self.cid);
                drop(st);
                deliver(sink.map(|s| vec![(s, json!({"jsonrpc": "2.0", "id": id, "result": {}}))]).unwrap_or_default());
                return Ok(());
            }
        }

        let ours = Value::String(s.new_id(&format!("s{}-", self.cid)));
        let token = match msg.pointer("/params/_meta/progressToken").cloned() {
            Some(t) => {
                let shared_token = s.new_id(&format!("p{}-", self.cid));
                st.tokens.insert(id_key(&Value::String(shared_token.clone())), (self.cid, t));
                msg["params"]["_meta"]["progressToken"] = Value::String(shared_token.clone());
                Some(id_key(&Value::String(shared_token)))
            }
            None => None,
        };
        let key = id_key(&ours);
        msg["id"] = ours;
        let now = Instant::now();
        st.pending.insert(key.clone(), Pending { cid: self.cid, id, sent: now, token: token.clone() });
        if let Some(c) = st.clients.get_mut(&self.cid) {
            c.last_sent = Some(now);
        }
        st.last = Some(now);
        if st.live.is_some() {
            if Shared::write(&mut st, &msg) {
                return Ok(());
            }
        } else if st.starting || start {
            st.queue.push(encode(&msg));
            if !st.starting {
                st.starting = true;
                let s = Arc::clone(s);
                thread::spawn(move || s.start());
            }
            return Ok(());
        }
        st.pending.remove(&key);
        if let Some(t) = token {
            st.tokens.remove(&t);
        }
        Err(if st.live.is_some() { "the MCP server exited before answering" } else { "the MCP server is not running" }
            .to_string())
    }

    pub(crate) fn lifetime_state(&self) -> lifetime::State {
        let st = lock(&self.shared.st);
        let idle_timeout = self.shared.spec.idle_timeout;
        match st.live.as_ref() {
            Some(l) => lifetime::State {
                running: true,
                pid: Some(l.server.pid()),
                last: st.last,
                in_flight: st.pending.len(),
                idle_timeout,
                keep_until: st.keep_until,
            },
            None => lifetime::State {
                running: false,
                pid: None,
                last: None,
                in_flight: 0,
                idle_timeout,
                keep_until: st.keep_until,
            },
        }
    }

    /// `mcp_lazy_lifetime` and `mcp-lazy keep/stop` for a shared server. Stop is
    /// refused while other sessions use it.
    pub(crate) fn lifetime(&self, name: &str, action: &Action) -> Result<String, String> {
        let others = lock(&self.shared.st).clients.len().saturating_sub(1);
        if matches!(action, Action::Stop) && others > 0 && self.lifetime_state().running {
            return Err(format!(
                "{name} is shared with {others} other session(s) and stays up while they use it; \
it stops on its own after its idle time"
            ));
        }
        let mut state = self.lifetime_state();
        let (text, stop) = lifetime::apply(name, &mut state, action)?;
        let mut st = lock(&self.shared.st);
        st.keep_until = state.keep_until;
        if stop {
            if !st.pending.is_empty() {
                return Err(format!("{name} got a new call meanwhile; try again"));
            }
            st.tokens.clear();
            st.asks.clear();
            if let Some(l) = st.live.take() {
                drop(st);
                log!("{name}: stopping the shared server on request");
                l.server.finish();
            }
        }
        Ok(text)
    }

    /// For `mcp-lazy status`.
    pub(crate) fn status_json(&self) -> Value {
        let st = lock(&self.shared.st);
        let mut v = match st.live.as_ref() {
            Some(l) => server_status(l.server.pid(), st.last.unwrap_or_else(Instant::now), st.pending.len()),
            None if st.starting => json!({"state": "starting"}),
            None => json!({"state": "sleeping"}),
        };
        v["shared_by"] = json!(st.clients.len());
        v["kept_secs"] =
            json!(st.keep_until.and_then(|k| k.checked_duration_since(Instant::now())).map(|d| d.as_secs()));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Seen(Mutex<Vec<Value>>);

    impl Sink for Seen {
        fn receive(&self, msg: Value) {
            lock(&self.0).push(msg);
        }

        fn disconnect(&self) {}
    }

    fn outbox(seen: &Arc<Seen>) -> Outbox {
        let sink = Arc::downgrade(seen) as Weak<dyn Sink>;
        Outbox { cid: 1, shared: Weak::new(), sink, q: Mutex::default(), ready: Condvar::new() }
    }

    #[test]
    fn a_queue_hands_over_in_order_and_ends_when_closed() {
        let seen = Arc::new(Seen::default());
        let out = outbox(&seen);
        for n in 0..100 {
            assert!(out.push(json!(n), 1 << 20));
        }
        assert_eq!(out.waiting(), 100);
        out.close();
        assert!(out.push(json!("late"), 1 << 20), "dropped without complaint");
        out.drain(None);
        assert_eq!(*lock(&seen.0), (0..100).map(|n| json!(n)).collect::<Vec<_>>());
        assert_eq!(out.waiting(), 0);
    }

    #[test]
    fn a_queue_over_its_limit_is_emptied_and_closed() {
        let seen = Arc::new(Seen::default());
        let out = outbox(&seen);
        let big = json!("x".repeat(5000));
        assert!(out.push(big.clone(), 1000), "one message alone is never too much");
        assert!(out.push(json!(1), 6000));
        assert!(!out.push(big.clone(), 6000), "more than the limit behind the others");
        assert!(out.push(big, 6000), "said once");
        out.drain(None);
        assert!(lock(&seen.0).is_empty());
    }

    #[test]
    fn weight_counts_strings_and_nodes() {
        assert_eq!(weight(&json!(1)), 32);
        assert_eq!(weight(&json!({"ab": ["xyz", null]})), 32 + 2 + 32 + (32 + 3) + 32);
    }
}
