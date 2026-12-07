//! `mcp-lazy hub`: one MCP entry that offers the servers of servers.json together.
//!
//! The client runs `mcp-lazy hub [--only a,b] [--except a,b]`, which connects to
//! the daemon like `connect` does and asks for a hub session. In that session:
//!
//! * Tool and prompt names get their server's prefix: `filesystem__read_file` is
//!   `read_file` of `filesystem`. Resource URIs and URI templates become
//!   `mcp-lazy://filesystem/<original URI>`. Requests are routed by that prefix
//!   and the prefix is removed before they reach the real server.
//! * `initialize` and the lists are answered from the same cache the daemon
//!   uses, so nothing runs until a request needs a server. Each server then
//!   starts on its own, for this session only (unless it is `shared`), and stops after its
//!   `idle_timeout`, exactly as with `connect`.
//! * `instructions` are the hub's own paragraph followed by each server's
//!   instructions under a `## <prefix>` heading.
//! * servers.json is read again every `MCP_LAZY_UPDATE_CHECK`: an added,
//!   removed or updated server is announced with `notifications/*/list_changed`.
//!   A removed server that is in the middle of a call finishes it first.

use crate::args::need_value;
use crate::cache::{LIST_METHODS, valid_name};
use crate::connect;
use crate::daemon::{Control, Daemon, id_key, load_all, lock};
use crate::lifetime::{self, Action};
use crate::log::log;
use crate::server::{self, Server, Spec, encode};
use crate::shared::{Link, Sink};
use crate::transport::Stream;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::process::ChildStdout;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};

/// First line a hub connection sends to the daemon (server names cannot start with `@`).
pub const HEADER: &str = "@hub";
/// Between the server prefix and a tool or prompt name.
pub const SEP: &str = "__";
/// Resource URIs become `mcp-lazy://<prefix>/<original URI>`.
pub const URI_SCHEME: &str = "mcp-lazy://";
/// Ids of the hub's own requests to a real server.
const INTERNAL: &str = "mcp-lazy-hub-int-";
/// Ids the hub gives to requests a real server sends to the client.
const FORWARDED: &str = "mcp-lazy-hub-req-";
const INTERNAL_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a merged list waits for the running servers, all of them together.
fn list_timeout() -> Duration {
    #[cfg(feature = "test-support")]
    if let Some(ms) = std::env::var("MCP_LAZY_HUB_LIST_TIMEOUT_MS").ok().and_then(|v| v.parse().ok()) {
        return Duration::from_millis(ms);
    }
    INTERNAL_TIMEOUT
}

const INTRO: &str = "This MCP server (mcp-lazy hub) combines several MCP servers. \
Every tool and prompt name starts with the name of the server it belongs to and two underscores: \
`files__read` is the `read` tool of the `files` server. Every resource URI starts with \
`mcp-lazy://<server>/`. The servers' own instructions follow, one section per server; \
where they name a tool, prompt or resource, add that server's prefix.";

const INTRO_SEARCH: &str = "This MCP server (mcp-lazy hub) gives access to the tools of several MCP servers \
through three tools: `list_tools` lists every tool's name by server, `search_tools` finds tools by keywords \
and returns their names, descriptions and input schemas, and `call_tool` calls one of them by name with its \
arguments. Every tool name starts with the name \
of the server it belongs to and two underscores: `files__read` is the `read` tool of the `files` server. \
Search before calling a tool whose exact name and arguments you do not know. Every resource URI starts with \
`mcp-lazy://<server>/`. The servers' own instructions follow, one section per server; where they name a tool, \
add that server's prefix and call it through `call_tool`.";

/// `--search`: the three tools offered instead of every server's tools.
const LIST_TOOL: &str = "list_tools";
const SEARCH_TOOL: &str = "search_tools";
const CALL_TOOL: &str = "call_tool";
const SEARCH_LIMIT: usize = 8;
const SEARCH_MAX: usize = 50;
/// `search_tools` with keywords gives this much of each description.
const SHORT_DESCRIPTION: usize = 160;
/// How many tools `search_tools` describes in full at once.
const DESCRIBE_MAX: usize = 10;
/// The tools described in full fit in this many bytes; the rest are left for another
/// call. Antigravity cuts tool results somewhere past 10 KB, and the agent then reads
/// the rest back from disk or asks again.
const DESCRIBE_BUDGET: usize = 8_000;
/// In search mode, `initialize` waits at most this long for servers that are not cached yet
/// (a new version probes them all again): clients such as Antigravity give up after 5 s.
/// The others finish in the background; searches wait for them.
const SEARCH_INIT_WAIT: Duration = Duration::from_secs(2);
/// Past this size `list_tools` gives only how many tools each server has.
const CATALOG_MAX: usize = 16_000;

/// Which servers of servers.json the hub offers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Selection {
    only: Option<Vec<String>>,
    except: Vec<String>,
    /// `--search`: offer `search_tools` and `call_tool` instead of every tool.
    search: bool,
}

impl Selection {
    pub fn wants(&self, name: &str) -> bool {
        self.only.as_ref().is_none_or(|o| o.iter().any(|n| n == name)) && !self.except.iter().any(|n| n == name)
    }

    fn to_json(&self) -> Value {
        json!({ "only": self.only, "except": self.except, "search": self.search })
    }

    /// The rest of the header line after `@hub`.
    pub fn from_header(rest: &str) -> Result<Selection, String> {
        let rest = rest.trim();
        if rest.is_empty() {
            return Ok(Selection::default());
        }
        let v: Value = serde_json::from_str(rest).map_err(|e| format!("bad hub header: {e}"))?;
        let names = |key: &str| -> Option<Vec<String>> {
            v.get(key)?.as_array().map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
        };
        Ok(Selection {
            only: names("only"),
            except: names("except").unwrap_or_default(),
            search: v.get("search").and_then(Value::as_bool).unwrap_or(false),
        })
    }
}

fn split_list(s: &str) -> Vec<String> {
    s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()
}

/// `mcp-lazy hub [--only a,b] [--except a,b] [--search]`: what the MCP client runs.
pub fn run(args: &[String]) -> Result<(), String> {
    let sel = Selection::from_args(args)?;
    // Older daemons read only `only` and `except` and ignore `cwd` and `search`.
    let mut header = sel.to_json();
    header["cwd"] = json!(connect::cwd());
    connect::run_with(&format!("{HEADER} {header}\n"), "hub")
}

impl Selection {
    /// The selection of `mcp-lazy hub ARGS`.
    pub fn from_args(args: &[String]) -> Result<Selection, String> {
        let mut sel = Selection::default();
        let mut it = args.iter();
        while let Some(a) = it.next() {
            let (flag, inline) = match a.split_once('=') {
                Some((f, v)) => (f, Some(v.to_string())),
                None => (a.as_str(), None),
            };
            let usage = "usage: mcp-lazy hub [--only a,b] [--except a,b] [--search]";
            let mut value = || need_value(flag, inline.as_ref().or_else(|| it.next()), usage);
            match flag {
                "--only" => sel.only = Some(split_list(&value()?)),
                "--except" => sel.except = split_list(&value()?),
                "--search" if inline.is_none() => sel.search = true,
                _ => return Err(format!("unknown argument {a:?}; {usage}")),
            }
        }
        Ok(sel)
    }
}

/// Every tool's name by server, one line each: the `list_tools` answer, so the agent can see what
/// there is before it searches. Servers with the same tools share a line.
fn catalog(tools: &[Value]) -> String {
    let mut by_server: Vec<(String, Vec<String>)> = Vec::new();
    for t in tools {
        let Some(name) = t.get("name").and_then(Value::as_str) else { continue };
        let (server, short) = name.split_once(SEP).unwrap_or(("mcp-lazy", name));
        match by_server.iter_mut().find(|(s, _)| s == server) {
            Some((_, names)) => names.push(short.to_string()),
            None => by_server.push((server.to_string(), vec![short.to_string()])),
        }
    }
    let mut lines: Vec<(Vec<String>, Vec<String>)> = Vec::new();
    for (server, names) in by_server {
        match lines.iter_mut().find(|(_, n)| *n == names) {
            Some((servers, _)) => servers.push(server),
            None => lines.push((vec![server], names)),
        }
    }
    let full: Vec<String> =
        lines.iter().map(|(servers, names)| format!("- {}: {}", servers.join(", "), names.join(", "))).collect();
    let full = full.join("\n");
    if full.len() <= CATALOG_MAX {
        return full;
    }
    let counts: Vec<String> =
        lines.iter().map(|(servers, names)| format!("- {}: {} tools", servers.join(", "), names.len())).collect();
    counts.join("\n")
}

/// The definitions of `list_tools`, `search_tools` and `call_tool`. `servers`: the prefixes on offer.
fn search_tool_defs(servers: &[String]) -> Value {
    json!({"tools": [
        {
            "name": LIST_TOOL,
            "description": format!(
                "List the names of every tool of the hub's MCP servers ({}), by server, in a few lines: \
    call it first when you do not know which tools there are, then `{SEARCH_TOOL}` for the ones you need.",
                servers.join(", ")
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "server": {"type": "string", "enum": servers, "description": "Only this server's tools."}
                }
            },
            "annotations": {"title": "List tools", "readOnlyHint": true, "openWorldHint": false}
        },
        {
            "name": SEARCH_TOOL,
            "description": format!(
                "Find tools of the hub's MCP servers. With `query` (keywords), the best matches come back short: \
    name, first line of the description and hints (readOnlyHint, destructiveHint, ...). With `names` (full names, \
    from a search or `{LIST_TOOL}`), those tools come back in full with their input schemas, ready for `{CALL_TOOL}`."
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Keywords to look for in tool names and descriptions, e.g. \"send mail\" or \"plane workitem\"."},
                    "names": {"type": "array", "items": {"type": "string"}, "maxItems": DESCRIBE_MAX, "description": "Full tool names (server__tool) to get in full, with their input schemas."},
                    "server": {"type": "string", "enum": servers, "description": "Only this server's tools."},
                    "limit": {"type": "integer", "minimum": 1, "maximum": SEARCH_MAX, "description": format!("At most this many tools with a query (default {SEARCH_LIMIT}).")}
                }
            },
            "annotations": {"title": "Search tools", "readOnlyHint": true, "openWorldHint": false}
        },
        {
            "name": CALL_TOOL,
            "description": format!("Call a tool that `{SEARCH_TOOL}` found, by its full name (`server__tool`), with arguments that follow its input schema. \
    Its annotations, when the server gives them, say whether it only reads (`readOnlyHint`) or may change or delete things (`destructiveHint`)."),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "The tool's full name, e.g. files__read."},
                    "arguments": {"type": "object", "description": "The tool's arguments."}
                },
                "required": ["name"]
            },
            "annotations": {"title": "Call a tool"}
        }
    ]})
}

/// A tool as `search_tools` gives it: `full` adds the input schema (`names`), otherwise
/// only the first line of the description, so a search stays short (Antigravity cuts
/// tool results past a few KB). Both keep the server's boolean hints, which say whether
/// the tool only reads or may change or delete things: call_tool cannot carry them to
/// the client, so the agent gets them here.
fn tool_entry(t: &Value, full: bool) -> Value {
    let mut e = json!({"name": t["name"]});
    let desc = t.get("description").and_then(Value::as_str).unwrap_or("");
    e["description"] = if full {
        json!(desc)
    } else {
        let first = desc.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
        let mut short: String = first.chars().take(SHORT_DESCRIPTION).collect();
        if short.len() < first.len() {
            short.push('…');
        }
        json!(short)
    };
    if full {
        e["inputSchema"] = t.get("inputSchema").cloned().unwrap_or_else(|| json!({"type": "object"}));
    }
    let hints: serde_json::Map<String, Value> = t
        .get("annotations")
        .and_then(Value::as_object)
        .map(|a| {
            a.iter()
                .filter(|(k, v)| k.ends_with("Hint") && v.is_boolean())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default();
    if !hints.is_empty() {
        e["annotations"] = Value::Object(hints);
    }
    e
}

/// The `search_tools` answer for keywords over `tools` (as `tools/list` gives them, prefixed):
/// the best matches, short.
fn search_tools(tools: &[Value], query: &str, server: Option<&str>, limit: usize) -> Value {
    let lower = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or("").to_lowercase();
    let in_server = |t: &&Value| {
        server
            .is_none_or(|s| t.get("name").and_then(Value::as_str).is_some_and(|n| n.starts_with(&format!("{s}{SEP}"))))
    };
    let terms: Vec<String> = query
        .to_lowercase()
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty())
        .map(String::from)
        .collect();
    let mut scored: Vec<(usize, usize, &Value)> = tools
        .iter()
        .filter(in_server)
        .enumerate()
        .filter_map(|(i, t)| {
            let name = lower(t.get("name"));
            let desc = lower(t.get("description"));
            let mut score = 0;
            let mut hits = 0;
            for term in &terms {
                let (n, d) = (name.contains(term.as_str()), desc.contains(term.as_str()));
                score += 3 * usize::from(n) + usize::from(d);
                hits += usize::from(n || d);
            }
            // Tools that match every keyword come first.
            (score > 0).then_some((hits * 1000 + score, i, t))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let found: Vec<Value> =
        scored.into_iter().take(limit.clamp(1, SEARCH_MAX)).map(|(_, _, t)| tool_entry(t, false)).collect();
    json!({"tools": found})
}

/// The `search_tools` answer for `names`: those tools in full, and the names not found.
fn describe_tools(tools: &[Value], names: &[String]) -> Value {
    let mut found = Vec::new();
    let mut unknown = Vec::new();
    let mut later = Vec::new();
    let mut size = 0;
    for n in names {
        match tools.iter().find(|t| t.get("name").and_then(Value::as_str) == Some(n.as_str())) {
            Some(t) => {
                let e = tool_entry(t, true);
                let len = e.to_string().len();
                // Always at least one, however long.
                if !found.is_empty() && (!later.is_empty() || size + len > DESCRIBE_BUDGET) {
                    later.push(n.clone());
                    continue;
                }
                size += len;
                found.push(e);
            }
            None => unknown.push(n.clone()),
        }
    }
    let mut v = json!({"tools": found});
    if !unknown.is_empty() {
        v["unknown"] = json!(unknown);
    }
    if !later.is_empty() {
        v["next"] = json!(format!(
            "Not described, to keep this answer short: {}. Call {SEARCH_TOOL} with names set to those for them.",
            later.join(", ")
        ));
    }
    v
}

/// A server name as it appears in tool names: `[A-Za-z0-9_-]` only.
fn prefix_of(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect()
}

fn wrap_uri(prefix: &str, uri: &str) -> String {
    format!("{URI_SCHEME}{prefix}/{uri}")
}

/// `mcp-lazy://<prefix>/<rest>` -> (`prefix`, `rest`).
fn unwrap_uri(uri: &str) -> Option<(&str, &str)> {
    uri.strip_prefix(URI_SCHEME)?.split_once('/')
}

fn wrap_in_place(prefix: &str, v: Option<&mut Value>) {
    if let Some(v) = v
        && let Some(s) = v.as_str()
    {
        *v = Value::String(wrap_uri(prefix, s));
    }
}

/// Give list items their server's prefix.
fn prefix_item(prefix: &str, method: &str, mut item: Value) -> Value {
    match method {
        "tools/list" | "prompts/list" => {
            if let Some(n) = item.get("name").and_then(Value::as_str) {
                item["name"] = Value::String(format!("{prefix}{SEP}{n}"));
            }
        }
        "resources/list" => wrap_in_place(prefix, item.get_mut("uri")),
        _ => wrap_in_place(prefix, item.get_mut("uriTemplate")),
    }
    item
}

/// Resource links and embedded resources in a content item.
fn prefix_content(prefix: &str, c: &mut Value) {
    match c.get("type").and_then(Value::as_str) {
        Some("resource_link") => wrap_in_place(prefix, c.get_mut("uri")),
        Some("resource") => wrap_in_place(prefix, c.pointer_mut("/resource/uri")),
        _ => {}
    }
}

/// Make URIs in a real server's answer point back through the hub.
fn prefix_result(prefix: &str, method: &str, result: &mut Value) {
    let each = |v: Option<&mut Value>, f: &mut dyn FnMut(&mut Value)| {
        if let Some(a) = v.and_then(Value::as_array_mut) {
            a.iter_mut().for_each(f);
        }
    };
    match method {
        "resources/read" => each(result.get_mut("contents"), &mut |c| wrap_in_place(prefix, c.get_mut("uri"))),
        "tools/call" => each(result.get_mut("content"), &mut |c| prefix_content(prefix, c)),
        "prompts/get" => each(result.get_mut("messages"), &mut |m| {
            if let Some(c) = m.get_mut("content") {
                prefix_content(prefix, c);
            }
        }),
        _ => {}
    }
}

struct Live {
    server: Server,
    /// Client requests sent to this server and not answered yet.
    in_flight: HashSet<String>,
    last: Instant,
    generation: u64,
}

struct BState {
    spec: Spec,
    /// The cached `initialize` and lists, as `Cache::load` returns them.
    cached: Option<Value>,
    live: Option<Live>,
    starting: bool,
    /// Lines (and the request ids to track) waiting for the server to start.
    queue: Vec<(Vec<u8>, Option<String>)>,
    /// No longer in servers.json (or no longer selected).
    removed: bool,
    /// Kept up at least until then (`mcp_lazy_lifetime extend`, `mcp-lazy keep`).
    keep_until: Option<Instant>,
    /// Its lists are being read from the cache or probed (see `sync`).
    loading: bool,
}

struct Backend {
    name: String,
    prefix: String,
    st: Mutex<BState>,
    generation: AtomicU64,
    /// The hub's own requests waiting for an answer.
    internal: Mutex<HashMap<String, mpsc::Sender<Value>>>,
    /// For a shared server: this hub's attachment, made on its first request.
    link: Mutex<Option<Link>>,
    /// Ends a start in progress when the client leaves.
    abort: server::Abort,
}

/// Hands a shared server's messages for this hub to the hub, as its pump would.
struct HubSink {
    hub: Weak<Hub>,
    b: Weak<Backend>,
}

impl Sink for HubSink {
    fn receive(&self, m: Value) {
        if let (Some(hub), Some(b)) = (self.hub.upgrade(), self.b.upgrade()) {
            hub.on_server_message(&b, m, None);
        }
    }

    fn disconnect(&self) {
        if let Some(hub) = self.hub.upgrade() {
            hub.closed.store(true, Ordering::SeqCst);
            // Not through `writer`: the write that is stuck holds its lock.
            hub.conn.hang_up();
        }
    }
}

impl Backend {
    fn new(name: String, prefix: String, spec: Spec) -> Backend {
        Backend {
            name,
            prefix,
            st: Mutex::new(BState {
                loading: false,
                spec,
                cached: None,
                live: None,
                starting: false,
                queue: Vec::new(),
                removed: false,
                keep_until: None,
            }),
            generation: AtomicU64::new(0),
            internal: Mutex::new(HashMap::new()),
            link: Mutex::new(None),
            abort: server::Abort::default(),
        }
    }

    fn shared(&self) -> bool {
        lock(&self.st).spec.shared
    }

    fn is_live(&self) -> bool {
        if let Some(l) = lock(&self.link).as_ref() {
            return l.is_live();
        }
        lock(&self.st).live.is_some()
    }

    /// Requests of this hub that the server has not answered yet.
    fn in_flight(&self) -> usize {
        if let Some(l) = lock(&self.link).as_ref() {
            return l.in_flight();
        }
        lock(&self.st).live.as_ref().map_or(0, |l| l.in_flight.len())
    }

    fn lists(&self) -> Value {
        lock(&self.st).cached.as_ref().map(|c| c["lists"].clone()).unwrap_or(Value::Null)
    }
}

struct Hub {
    d: Arc<Daemon>,
    sel: Selection,
    /// The hub connector's working directory, for servers without `cwd`.
    cwd: Option<String>,
    writer: Mutex<Stream>,
    /// The same connection, to close it while a write to it is stuck.
    conn: Stream,
    closed: AtomicBool,
    init_params: Mutex<Option<Value>>,
    backends: Mutex<BTreeMap<String, Arc<Backend>>>,
    /// Client request id -> (server name, method), until answered.
    calls: Mutex<HashMap<String, (String, String)>>,
    /// Hub id of a server-to-client request -> (server name, the server's id).
    forwarded: Mutex<HashMap<String, (String, Value)>>,
    next_id: AtomicU64,
    log_level: Mutex<Option<Value>>,
    sync_lock: Mutex<()>,
}

pub fn serve(d: Arc<Daemon>, sel: Selection, cwd: Option<String>, reader: BufReader<Stream>, writer: Stream) {
    log!("hub: new session ({})", sel.to_json());
    let conn = match writer.try_clone() {
        Ok(c) => c,
        Err(e) => {
            log!("hub: {e}");
            return;
        }
    };
    let hub = Arc::new(Hub {
        d,
        sel,
        cwd,
        writer: Mutex::new(writer),
        conn,
        closed: AtomicBool::new(false),
        init_params: Mutex::new(None),
        backends: Mutex::new(BTreeMap::new()),
        calls: Mutex::new(HashMap::new()),
        forwarded: Mutex::new(HashMap::new()),
        next_id: AtomicU64::new(1),
        log_level: Mutex::new(None),
        sync_lock: Mutex::new(()),
    });
    {
        let h = Arc::clone(&hub);
        thread::spawn(move || h.watch());
    }
    let weak: Weak<dyn Control> = Arc::downgrade(&hub) as Weak<dyn Control>;
    let reg = hub.d.register(weak);
    hub.run(reader);
    hub.d.unregister(reg);
    hub.closed.store(true, Ordering::SeqCst);
    hub.conn.hang_up();
    let all: Vec<Arc<Backend>> = lock(&hub.backends).values().cloned().collect();
    for b in all {
        // A server that is still starting has nobody left to start for.
        b.abort.cancel();
        // Lists still waiting for this server stop waiting.
        lock(&b.internal).clear();
        drop(lock(&b.link).take());
        let live = lock(&b.st).live.take();
        if let Some(l) = live {
            l.server.finish();
        }
    }
}

impl Control for Hub {
    fn status(&self) -> Value {
        self.status_json()
    }

    fn control(&self, server: &str, action: &Action) -> Option<Result<String, String>> {
        let b = lock(&self.backends).get(server).cloned()?;
        Some(self.lifetime(&b, action))
    }
}

impl Hub {
    /// Servers of this hub that offer the lifetime tool.
    fn lifetime_servers(&self) -> Vec<String> {
        self.active().into_iter().filter(|b| lock(&b.st).spec.lifetime_tool).map(|b| b.name.clone()).collect()
    }

    fn lifetime(&self, b: &Backend, action: &Action) -> Result<String, String> {
        if let Some(l) = lock(&b.link).as_ref() {
            return l.lifetime(&b.name, action);
        }
        let mut st = lock(&b.st);
        let mut state = match &st.live {
            Some(l) => lifetime::State {
                running: true,
                pid: Some(l.server.pid()),
                last: Some(l.last),
                in_flight: l.in_flight.len(),
                idle_timeout: st.spec.idle_timeout,
                keep_until: st.keep_until,
            },
            None => lifetime::State {
                running: false,
                pid: None,
                last: None,
                in_flight: 0,
                idle_timeout: st.spec.idle_timeout,
                keep_until: st.keep_until,
            },
        };
        let (text, stop) = lifetime::apply(&b.name, &mut state, action)?;
        st.keep_until = state.keep_until;
        let taken = if stop { st.live.take() } else { None };
        drop(st);
        if let Some(l) = taken {
            log!("hub: {}: stopping the real server on request", b.name);
            l.server.finish();
        }
        Ok(text)
    }

    /// Answer `tools/call mcp_lazy_lifetime {server, ...}` here.
    fn lifetime_call(&self, id: &Value, msg: &Value) {
        let args = msg.pointer("/params/arguments").cloned().unwrap_or_else(|| json!({}));
        let server = args.get("server").and_then(Value::as_str).unwrap_or("");
        let result = (|| {
            let offered = self.lifetime_servers();
            if !offered.iter().any(|n| n == server) {
                return Err(format!("`server` must be one of: {}", offered.join(", ")));
            }
            let b = lock(&self.backends).get(server).cloned().ok_or("no such server")?;
            let action = Action::from_args(&args)?;
            self.lifetime(&b, &action)
        })();
        let result = match result {
            Ok(t) => lifetime::text_result(&t, false),
            Err(e) => lifetime::text_result(&e, true),
        };
        self.reply(id, result);
    }

    fn status_json(&self) -> Value {
        let backends: Vec<Arc<Backend>> = lock(&self.backends).values().cloned().collect();
        let params = lock(&self.init_params).clone();
        let servers: Vec<Value> = backends
            .iter()
            .map(|b| {
                let shared = lock(&b.link).as_ref().map(Link::status_json);
                let st = lock(&b.st);
                let mut v = match (shared, &st.live) {
                    (Some(v), _) => v,
                    (None, Some(l)) => crate::daemon::server_status(l.server.pid(), l.last, l.in_flight.len()),
                    (None, None) if st.starting => json!({"state": "starting"}),
                    (None, None) => {
                        let d = &self.d;
                        match params.as_ref().and_then(|p| d.cache.failure(&d.paths.cache_dir, &b.name, &st.spec, p)) {
                            Some(f) => json!({"state": "failed", "error": f.error}),
                            None => json!({"state": "sleeping"}),
                        }
                    }
                };
                v["name"] = json!(b.name);
                v["shared"] = json!(st.spec.shared);
                v["idle_timeout_secs"] = json!(st.spec.idle_timeout.map(|d| d.as_secs()));
                if !st.spec.shared {
                    v["kept_secs"] = json!(
                        st.keep_until.and_then(|k| k.checked_duration_since(Instant::now())).map(|d| d.as_secs())
                    );
                }
                v
            })
            .collect();
        json!({"kind": "hub", "name": "hub", "selection": self.sel.to_json(), "servers": servers})
    }

    fn send(&self, v: &Value) {
        let mut w = lock(&self.writer);
        if w.write_all(&encode(v)).and_then(|_| w.flush()).is_err() {
            self.closed.store(true, Ordering::SeqCst);
        }
    }

    fn reply(&self, id: &Value, result: Value) {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    fn reply_error(&self, id: &Value, code: i64, message: &str) {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}));
    }

    fn new_id(&self, kind: &str) -> String {
        format!("{kind}{}", self.next_id.fetch_add(1, Ordering::SeqCst))
    }

    /// The servers on offer, by name.
    fn active(&self) -> Vec<Arc<Backend>> {
        lock(&self.backends).values().filter(|b| !lock(&b.st).removed).cloned().collect()
    }

    /// The server whose prefix starts `name` (the longest, if several do), and the name without it.
    fn by_name(&self, name: &str) -> Option<(Arc<Backend>, String)> {
        self.active()
            .into_iter()
            .filter(|b| name.len() > b.prefix.len() + SEP.len() && name.starts_with(&format!("{}{SEP}", b.prefix)))
            .max_by_key(|b| b.prefix.len())
            .map(|b| {
                let rest = name[b.prefix.len() + SEP.len()..].to_string();
                (b, rest)
            })
    }

    fn by_uri(&self, uri: &str) -> Option<(Arc<Backend>, String)> {
        let (prefix, rest) = unwrap_uri(uri)?;
        let b = self.active().into_iter().find(|b| b.prefix == prefix)?;
        Some((b, rest.to_string()))
    }

    /// Pick the server for a request and take the hub's prefix off its params.
    fn route(&self, method: &str, params: &mut Value) -> Result<Arc<Backend>, String> {
        let field = match method {
            "tools/call" | "prompts/get" => "/name",
            "resources/read" | "resources/subscribe" | "resources/unsubscribe" => "/uri",
            "completion/complete" => match params.pointer("/ref/type").and_then(Value::as_str) {
                Some("ref/prompt") => "/ref/name",
                Some("ref/resource") => "/ref/uri",
                _ => return Err("completion/complete: unknown ref type".into()),
            },
            _ => return Err(format!("Method not found: {method}")),
        };
        let given = params.pointer(field).and_then(Value::as_str).unwrap_or("").to_string();
        let found = if field.ends_with("uri") { self.by_uri(&given) } else { self.by_name(&given) };
        let (b, rest) = found.ok_or_else(|| {
            let what = if field.ends_with("uri") { "resource" } else { method.split('/').next().unwrap_or("item") };
            format!("mcp-lazy hub: no server offers the {what} {given:?}")
        })?;
        if let Some(v) = params.pointer_mut(field) {
            *v = Value::String(rest);
        }
        Ok(b)
    }

    /// Send one line to a server. `start` starts it when it is down; otherwise the
    /// line is dropped (it is a notification). Returns false when the write failed.
    fn deliver(self: &Arc<Self>, b: &Arc<Backend>, raw: Vec<u8>, track: Option<String>, start: bool) -> bool {
        if b.shared() {
            let Ok(msg) = serde_json::from_slice::<Value>(&raw) else { return true };
            let spec = lock(&b.st).spec.clone();
            let mut link = lock(&b.link);
            if link.is_none() {
                if !start {
                    return true;
                }
                let params = lock(&self.init_params).clone().unwrap_or_else(|| json!({}));
                let sink: Arc<dyn Sink> = Arc::new(HubSink { hub: Arc::downgrade(self), b: Arc::downgrade(b) });
                *link = Some(self.d.shared.link(&b.name, &spec, &params, Arc::downgrade(&sink), Some(sink)));
            }
            let l = link.as_ref().expect("just set");
            let failed = l.send(msg, start).is_err();
            drop(link);
            return !(failed && track.is_some());
        }
        let mut st = lock(&b.st);
        if let Some(l) = st.live.as_mut() {
            if let Some(k) = &track {
                l.in_flight.insert(k.clone());
            }
            l.last = Instant::now();
            if l.server.write_raw(&raw).is_ok() {
                return true;
            }
            if let Some(k) = &track {
                l.in_flight.remove(k);
            }
            return false;
        }
        if st.starting || start {
            st.queue.push((raw, track));
            if !st.starting {
                st.starting = true;
                let (hub, b) = (Arc::clone(self), Arc::clone(b));
                thread::spawn(move || hub.start(b));
            }
        }
        true
    }

    /// Start a server, run the handshake, send what was queued, and pump its output.
    fn start(self: Arc<Self>, b: Arc<Backend>) {
        let params = lock(&self.init_params).clone().unwrap_or_else(|| json!({}));
        let spec = lock(&b.st).spec.clone();
        let started = server::start(&b.name, &spec, &params, self.d.start_timeout, &b.abort);
        match started {
            Ok((srv, out, init)) => {
                let generation = b.generation.fetch_add(1, Ordering::SeqCst) + 1;
                let mut live = Live { server: srv, in_flight: HashSet::new(), last: Instant::now(), generation };
                let level = lock(&self.log_level).clone();
                if let (Some(level), Some(_)) = (level, init.pointer("/capabilities/logging")) {
                    let id = self.new_id(INTERNAL);
                    let msg =
                        json!({"jsonrpc": "2.0", "id": id, "method": "logging/setLevel", "params": {"level": level}});
                    let _ = live.server.send(&msg);
                }
                let mut st = lock(&b.st);
                if self.closed.load(Ordering::SeqCst) {
                    // The client left while it was starting.
                    st.starting = false;
                    st.queue.clear();
                    drop(st);
                    live.server.finish();
                    return;
                }
                for (raw, track) in std::mem::take(&mut st.queue) {
                    if let Some(k) = track {
                        live.in_flight.insert(k);
                    }
                    // A failed write shows up as the server's exit in the pump.
                    let _ = live.server.write_raw(&raw);
                }
                st.live = Some(live);
                st.starting = false;
                drop(st);
                log!("hub: {}: started the real server", b.name);
                thread::spawn(move || self.pump(b, out, generation));
            }
            Err(e) => {
                log!("hub: {}: {e}", b.name);
                let queue = {
                    let mut st = lock(&b.st);
                    st.starting = false;
                    std::mem::take(&mut st.queue)
                };
                for key in queue.into_iter().filter_map(|(_, k)| k) {
                    lock(&self.calls).remove(&key);
                    if let Ok(id) = serde_json::from_str::<Value>(&key) {
                        self.reply_error(&id, -32603, &format!("mcp-lazy: {}: {e}", b.name));
                    }
                }
            }
        }
    }

    /// Server -> client, putting the hub's prefixes into what passes.
    fn pump(self: Arc<Self>, b: Arc<Backend>, mut out: BufReader<ChildStdout>, generation: u64) {
        loop {
            let mut line = Vec::new();
            match out.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let Ok(m) = serde_json::from_slice::<Value>(&line) else { continue };
            self.on_server_message(&b, m, Some(generation));
        }
        let orphans = {
            let mut st = lock(&b.st);
            if st.live.as_ref().is_some_and(|l| l.generation == generation) {
                let l = st.live.take().expect("checked above");
                drop(st);
                lock(&b.internal).clear();
                let why = l.server.explain("the MCP server exited before answering");
                let ids = l.in_flight.clone();
                l.server.finish();
                log!("hub: {}: the real server exited", b.name);
                (ids, why)
            } else {
                (HashSet::new(), String::new())
            }
        };
        let (orphans, why) = orphans;
        for key in orphans {
            lock(&self.calls).remove(&key);
            if let Ok(id) = serde_json::from_str::<Value>(&key) {
                self.reply_error(&id, -32603, &format!("mcp-lazy: {}: {why}", b.name));
            }
        }
    }

    /// One message from a server (its own process or a shared one) to the client.
    fn on_server_message(&self, b: &Backend, mut m: Value, generation: Option<u64>) {
        let method = m.get("method").and_then(Value::as_str).map(String::from);
        match (method, m.get("id").cloned()) {
            (None, Some(id)) => {
                let key = id_key(&id);
                if let Some(tx) = lock(&b.internal).remove(&key) {
                    let _ = tx.send(m);
                    return;
                }
                if id.as_str().is_some_and(|s| s.starts_with(INTERNAL)) {
                    return; // an answer nobody waits for (logging/setLevel)
                }
                if let Some(l) = lock(&b.st).live.as_mut().filter(|l| Some(l.generation) == generation) {
                    l.in_flight.remove(&key);
                    l.last = Instant::now();
                }
                let call = lock(&self.calls).remove(&key);
                if let (Some((_, method)), Some(result)) = (call, m.get_mut("result")) {
                    prefix_result(&b.prefix, &method, result);
                }
                self.send(&m);
            }
            (Some(_), Some(id)) => {
                // A request to the client: give it an id that cannot clash with another server's.
                let hub_id = Value::String(self.new_id(FORWARDED));
                lock(&self.forwarded).insert(id_key(&hub_id), (b.name.clone(), id));
                m["id"] = hub_id;
                self.send(&m);
            }
            (Some(method), None) => {
                match method.as_str() {
                    "notifications/resources/updated" => wrap_in_place(&b.prefix, m.pointer_mut("/params/uri")),
                    "notifications/cancelled" => {
                        if let Some(r) = m.pointer_mut("/params/requestId") {
                            let mut fw = lock(&self.forwarded);
                            let hub_key =
                                fw.iter().find(|(_, (n, orig))| *n == b.name && orig == r).map(|(k, _)| k.clone());
                            if let Some(k) = hub_key {
                                fw.remove(&k);
                                if let Ok(v) = serde_json::from_str(&k) {
                                    *r = v;
                                }
                            }
                        }
                    }
                    _ => {}
                }
                self.send(&m);
            }
            (None, None) => {}
        }
    }

    /// Ask a running server something on the hub's own account, waiting until `deadline`.
    fn internal(&self, b: &Backend, method: &str, params: Value, deadline: Instant) -> Option<Value> {
        if Instant::now() >= deadline {
            return None;
        }
        let id = self.new_id(INTERNAL);
        let key = id_key(&Value::String(id.clone()));
        let (tx, rx) = mpsc::channel();
        lock(&b.internal).insert(key.clone(), tx);
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let shared = lock(&b.link).as_ref().map(|l| l.is_live() && l.send(msg.clone(), false).is_ok());
        let sent = if let Some(sent) = shared {
            sent
        } else {
            match lock(&b.st).live.as_mut() {
                Some(l) => {
                    l.last = Instant::now();
                    l.server.send(&msg).is_ok()
                }
                None => false,
            }
        };
        // Disconnected (the session ended, see `serve`) also ends the wait.
        let answer = if sent { rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok() } else { None };
        lock(&b.internal).remove(&key);
        answer?.get("result").cloned()
    }

    /// One server's items for a list method: from the running server if there
    /// is one (its list may have changed), else from the cache.
    fn items(&self, b: &Backend, method: &str, field: &str, deadline: Instant) -> Vec<Value> {
        // Still being probed (search mode does not wait for it at `initialize`): wait here.
        while lock(&b.st).loading && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        let lists = b.lists();
        let Some(cached) = lists.get(method) else { return Vec::new() };
        if b.is_live() {
            let mut items = Vec::new();
            let mut cursor: Option<Value> = None;
            let mut ok = false;
            for _ in 0..100 {
                let params = cursor.as_ref().map_or_else(|| json!({}), |c| json!({ "cursor": c }));
                let Some(r) = self.internal(b, method, params, deadline) else { break };
                items.extend(r.get(field).and_then(Value::as_array).cloned().unwrap_or_default());
                cursor = r.get("nextCursor").filter(|c| !c.is_null()).cloned();
                if cursor.is_none() {
                    ok = true;
                    break;
                }
            }
            if ok {
                return items;
            }
        }
        cached.get(field).and_then(Value::as_array).cloned().unwrap_or_default()
    }

    fn merged(&self, method: &str) -> Value {
        let field = LIST_METHODS.iter().find(|(m, _, _)| *m == method).map(|(_, _, f)| *f).unwrap_or("tools");
        let deadline = Instant::now() + list_timeout();
        let active = self.active();
        // Every server at once, under one deadline: a busy one does not hold up the others.
        let lists: Vec<Vec<Value>> = thread::scope(|s| {
            let asks: Vec<_> = active.iter().map(|b| s.spawn(move || self.items(b, method, field, deadline))).collect();
            asks.into_iter().map(|a| a.join().unwrap_or_default()).collect()
        });
        let mut all = Vec::new();
        for (b, items) in active.iter().zip(lists) {
            all.extend(items.into_iter().map(|i| prefix_item(&b.prefix, method, i)));
        }
        if method == "tools/list" {
            let servers = self.lifetime_servers();
            if !servers.is_empty() {
                all.push(lifetime::tool_def(Some(&servers)));
            }
        }
        json!({ field: all })
    }

    /// Bring the servers in line with servers.json. Returns the list_changed
    /// notifications the client should get. `periodic`: no client asked, so a
    /// server that failed to start may be left alone for a while.
    fn sync(&self, periodic: bool) -> Result<Vec<&'static str>, String> {
        let _one_at_a_time = lock(&self.sync_lock);
        let params = lock(&self.init_params).clone().ok_or("not initialized")?;
        let all = load_all(&self.d.paths)?;
        // None: the entry is there but invalid; keep the previous settings.
        let mut wanted: BTreeMap<String, Option<Spec>> = BTreeMap::new();
        for (name, v) in &all {
            if !self.sel.wants(name) {
                continue;
            }
            if !valid_name(name) {
                log!("hub: skipping {name:?}: invalid server name");
                continue;
            }
            match Spec::from_json(v) {
                Ok(s) => {
                    wanted.insert(name.clone(), Some(s.for_session(self.cwd.as_deref())));
                }
                Err(e) => {
                    log!("hub: {name}: {e}");
                    wanted.insert(name.clone(), None);
                }
            }
        }

        let before: BTreeMap<String, Value> = self.active().iter().map(|b| (b.name.clone(), b.lists())).collect();
        // The lifetime tool is the hub's own, not in any server's lists: compare
        // which servers it covers too (its `server` enum).
        let lifetime_before = self.lifetime_servers();
        let mut to_load = Vec::new();
        {
            let mut map = lock(&self.backends);
            for (name, b) in map.iter() {
                let mut st = lock(&b.st);
                if !wanted.contains_key(name) && !st.removed {
                    st.removed = true;
                    log!("hub: {name}: no longer offered");
                }
            }
            for (name, spec) in wanted {
                let prefix = prefix_of(&name);
                let clash = map.values().any(|o| o.name != name && o.prefix == prefix && !lock(&o.st).removed);
                if clash {
                    log!("hub: skipping {name}: another server already uses the prefix {prefix:?}");
                    continue;
                }
                match map.get(&name) {
                    Some(b) => {
                        let mut st = lock(&b.st);
                        if st.removed {
                            if spec.is_none() {
                                continue;
                            }
                            st.removed = false;
                            log!("hub: {name}: offered again");
                        }
                        // A shared server: attach to the one with the new settings once
                        // this hub has no call in flight there.
                        if st.spec.shared || spec.as_ref().is_some_and(|s| s.shared) {
                            let own = st.live.is_none() && !st.starting;
                            drop(st);
                            // The link's lock is never taken while holding `st` (see `deliver`).
                            let mut link = lock(&b.link);
                            if own && link.as_ref().is_none_or(|l| l.in_flight() == 0) {
                                let mut st = lock(&b.st);
                                if let Some(s) = spec
                                    && s != st.spec
                                {
                                    *link = None;
                                    st.spec = s;
                                }
                                to_load.push((Arc::clone(b), st.spec.clone()));
                            }
                            continue;
                        }
                        // A running server keeps its settings until it stops.
                        if st.live.is_none() && !st.starting {
                            if let Some(s) = spec {
                                st.spec = s;
                            }
                            to_load.push((Arc::clone(b), st.spec.clone()));
                        }
                    }
                    None => {
                        let Some(spec) = spec else { continue };
                        let b = Arc::new(Backend::new(name.clone(), prefix, spec.clone()));
                        map.insert(name, Arc::clone(&b));
                        to_load.push((b, spec));
                    }
                }
            }
        }

        // Cache hits are a file read; misses probe the server. In parallel, so one
        // slow server does not hold up the rest. In search mode `initialize` waits only
        // SEARCH_INIT_WAIT: the tools it lists do not depend on the servers' lists.
        let (tx, rx) = mpsc::channel();
        let mut pending = 0;
        for (b, spec) in to_load {
            {
                let mut st = lock(&b.st);
                if st.loading {
                    continue;
                }
                st.loading = true;
            }
            pending += 1;
            let d = Arc::clone(&self.d);
            let params = params.clone();
            let tx = tx.clone();
            thread::spawn(move || {
                let r = if periodic {
                    d.cache.refresh(&d.paths.cache_dir, &b.name, &spec, &params, d.update_check)
                } else {
                    d.cache.load(&d.paths.cache_dir, &b.name, &spec, &params).map(Some)
                };
                {
                    let mut st = lock(&b.st);
                    match r {
                        Ok(Some(v)) => st.cached = Some(v),
                        Ok(None) => {}
                        Err(e) => log!("hub: {}: {e}", b.name),
                    }
                    st.loading = false;
                }
                let _ = tx.send(());
            });
        }
        drop(tx);
        let deadline = (self.sel.search && !periodic).then(|| Instant::now() + SEARCH_INIT_WAIT);
        while pending > 0 {
            let done = match deadline {
                Some(d) => rx.recv_timeout(d.saturating_duration_since(Instant::now())).is_ok(),
                None => rx.recv().is_ok(),
            };
            if !done {
                log!("hub: {pending} server(s) still loading; answering without waiting for them");
                break;
            }
            pending -= 1;
        }

        let after: BTreeMap<String, Value> = self.active().iter().map(|b| (b.name.clone(), b.lists())).collect();
        let names: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
        let lifetime_changed = lifetime_before != self.lifetime_servers();
        let mut changed = Vec::new();
        for (method, _, _) in LIST_METHODS {
            let differs = names
                .iter()
                .any(|n| before.get(*n).and_then(|l| l.get(method)) != after.get(*n).and_then(|l| l.get(method)));
            let note = match method {
                "tools/list" => "notifications/tools/list_changed",
                "prompts/list" => "notifications/prompts/list_changed",
                _ => "notifications/resources/list_changed",
            };
            let differs = differs || (method == "tools/list" && lifetime_changed);
            if differs && !changed.contains(&note) {
                changed.push(note);
            }
        }
        Ok(changed)
    }

    /// `list_tools`, in search mode.
    fn list_call(&self, id: &Value, msg: &Value) {
        let server = msg.pointer("/params/arguments/server").and_then(Value::as_str).filter(|s| !s.is_empty());
        let merged = self.merged("tools/list");
        let tools: Vec<Value> = merged["tools"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter(|t| {
                server.is_none_or(|s| {
                    t.get("name").and_then(Value::as_str).is_some_and(|n| n.starts_with(&format!("{s}{SEP}")))
                })
            })
            .cloned()
            .collect();
        let mut text = if tools.is_empty() {
            format!("No tools{}.", server.map(|s| format!(" for {s:?}")).unwrap_or_default())
        } else {
            format!(
                "Tools by server; the full name is `server__tool`. Use `{SEARCH_TOOL}` to get one's arguments.\n{}",
                catalog(&tools)
            )
        };
        // Servers whose tools are not known, so the agent does not take them for absent.
        let missing = self.unavailable(server);
        if !missing.is_empty() {
            text.push_str("\nNot available now (the hub tries again later):\n");
            text.push_str(&missing.join("\n"));
        }
        self.reply(id, lifetime::text_result(&text, false));
    }

    /// `- name: why` for each server on offer (or `only` that one) whose lists
    /// are not known: still loading, or its probe failed.
    fn unavailable(&self, only: Option<&str>) -> Vec<String> {
        let params = lock(&self.init_params).clone();
        let mut out: Vec<String> = self
            .active()
            .iter()
            .filter(|b| only.is_none_or(|s| s == b.prefix))
            .filter_map(|b| {
                let st = lock(&b.st);
                if st.cached.is_some() {
                    return None;
                }
                let why = if st.loading {
                    "still loading".to_string()
                } else {
                    let d = &self.d;
                    match params.as_ref().and_then(|p| d.cache.failure(&d.paths.cache_dir, &b.name, &st.spec, p)) {
                        Some(f) => {
                            let first = f.error.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
                            let mut e: String = first.chars().take(SHORT_DESCRIPTION).collect();
                            if first.chars().count() > SHORT_DESCRIPTION {
                                e.push('…');
                            }
                            format!("failed to start: {e}")
                        }
                        None => "not loaded".to_string(),
                    }
                };
                Some(format!("- {}: {why}", b.prefix))
            })
            .collect();
        out.sort();
        out
    }

    /// `search_tools`, in search mode.
    fn search_call(&self, id: &Value, msg: &Value) {
        let args = msg.pointer("/params/arguments").cloned().unwrap_or_else(|| json!({}));
        let query = args.get("query").and_then(Value::as_str).unwrap_or("").trim();
        let server = args.get("server").and_then(Value::as_str).filter(|s| !s.is_empty());
        let limit = args.get("limit").and_then(Value::as_u64).map_or(SEARCH_LIMIT, |n| n as usize);
        let names: Vec<String> = args
            .get("names")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(String::from).take(DESCRIBE_MAX).collect())
            .unwrap_or_default();
        if names.is_empty() && query.is_empty() {
            return self.list_call(id, msg);
        }
        let merged = self.merged("tools/list");
        let tools = merged["tools"].as_array().map(Vec::as_slice).unwrap_or_default();
        if !names.is_empty() {
            let found = describe_tools(tools, &names);
            return self.reply(id, lifetime::text_result(&found.to_string(), false));
        }
        let mut found = search_tools(tools, query, server, limit);
        let text = if found["tools"].as_array().is_some_and(Vec::is_empty) {
            let servers: Vec<String> = self.active().iter().map(|b| b.prefix.clone()).collect();
            format!(
                "No tool matches {query:?}. Try other or fewer keywords (tool descriptions may be in another \
language), or `{LIST_TOOL}` to see every tool's name. Servers: {}.",
                servers.join(", ")
            )
        } else {
            found["next"] = json!(format!(
                "Call {SEARCH_TOOL} with names=[...] to get the input schemas of the tools you will use, then {CALL_TOOL}."
            ));
            found.to_string()
        };
        self.reply(id, lifetime::text_result(&text, false));
    }

    fn initialize(&self, id: Option<Value>, params: Value) {
        *lock(&self.init_params) = Some(params.clone());
        if let Err(e) = self.sync(false) {
            log!("hub: {e}");
            if let Some(id) = &id {
                self.reply_error(id, -32603, &format!("mcp-lazy hub: {e}"));
            }
            return;
        }
        let mut caps = json!({
            "tools": {"listChanged": true},
            "prompts": {"listChanged": true},
            "resources": {"listChanged": true},
        });
        let mut instructions = (if self.sel.search { INTRO_SEARCH } else { INTRO }).to_string();
        for b in self.active() {
            let st = lock(&b.st);
            let Some(init) = st.cached.as_ref().map(|c| &c["initialize"]) else { continue };
            if init.pointer("/capabilities/resources/subscribe") == Some(&Value::Bool(true)) {
                caps["resources"]["subscribe"] = Value::Bool(true);
            }
            for cap in ["completions", "logging"] {
                if init.pointer(&format!("/capabilities/{cap}")).is_some() {
                    caps[cap] = json!({});
                }
            }
            if let Some(text) =
                init.get("instructions").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty())
            {
                instructions.push_str(&format!("\n\n## {}\n\n{text}", b.prefix));
            }
        }
        let kept = self.lifetime_servers();
        if !kept.is_empty() {
            instructions.push_str(&format!(
                "\n\n## mcp-lazy\n\nmcp-lazy starts each server on demand and stops it after a while without use, \
which loses anything it holds unsaved. For {}, use the `{}` tool to keep a server running longer (extend) \
or to stop it when you are done (stop).",
                kept.join(", "),
                lifetime::TOOL
            ));
        }
        let result = json!({
            "protocolVersion": params.get("protocolVersion").cloned().unwrap_or(json!("2025-06-18")),
            "capabilities": caps,
            "serverInfo": {"name": "mcp-lazy-hub", "version": env!("CARGO_PKG_VERSION")},
            "instructions": instructions,
        });
        if let Some(id) = &id {
            self.reply(id, result);
        }
    }

    /// Stops idle servers, lets removed ones go, and re-reads servers.json.
    fn watch(self: Arc<Self>) {
        let mut last_check = Instant::now();
        let step = self.d.update_check.min(Duration::from_secs(1)).max(Duration::from_millis(200));
        while !self.closed.load(Ordering::SeqCst) {
            thread::sleep(step);
            let all: Vec<Arc<Backend>> = lock(&self.backends).values().cloned().collect();
            let mut gone = Vec::new();
            for b in all {
                // A removed shared server: leave it once this hub's calls are done.
                if lock(&b.st).removed && b.in_flight() == 0 {
                    drop(lock(&b.link).take());
                }
                let stopped = {
                    let mut st = lock(&b.st);
                    let (idle, removed) = (st.spec.idle_timeout, st.removed);
                    let kept = st.keep_until.is_some_and(|k| Instant::now() < k);
                    let stop = st.live.as_ref().is_some_and(|l| {
                        l.in_flight.is_empty() && (removed || (!kept && idle.is_some_and(|t| l.last.elapsed() >= t)))
                    });
                    if stop { st.live.take().map(|l| (l, removed, idle)) } else { None }
                };
                if let Some((l, removed, idle)) = stopped {
                    if removed {
                        log!("hub: {}: stopping the real server (no longer offered)", b.name);
                    } else {
                        log!(
                            "hub: {}: stopping the real server after {}s idle",
                            b.name,
                            idle.unwrap_or_default().as_secs()
                        );
                    }
                    l.server.finish();
                }
                let linked = lock(&b.link).is_some();
                let st = lock(&b.st);
                if st.removed && st.live.is_none() && !st.starting && !linked {
                    gone.push(b.name.clone());
                }
            }
            if !gone.is_empty() {
                let mut map = lock(&self.backends);
                for n in gone {
                    let still = map.get(&n).is_some_and(|b| {
                        let linked = lock(&b.link).is_some();
                        let st = lock(&b.st);
                        st.removed && st.live.is_none() && !st.starting && !linked
                    });
                    if still {
                        map.remove(&n);
                    }
                }
            }
            if last_check.elapsed() >= self.d.update_check && lock(&self.init_params).is_some() {
                last_check = Instant::now();
                match self.sync(true) {
                    Ok(notes) => {
                        for n in notes {
                            log!("hub: lists changed, sending {n}");
                            self.send(&json!({"jsonrpc": "2.0", "method": n}));
                        }
                    }
                    Err(e) => log!("hub: update check failed: {e}"),
                }
            }
        }
    }

    /// Client -> servers.
    fn run(self: &Arc<Self>, mut reader: BufReader<Stream>) {
        loop {
            let mut raw = Vec::new();
            match reader.read_until(b'\n', &mut raw) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let Ok(mut msg) = serde_json::from_slice::<Value>(&raw) else { continue };
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("").to_string();
            let id = msg.get("id").cloned();

            if method.is_empty() {
                // The client's answer to a request one of the servers made.
                let Some(id) = id else { continue };
                let Some((name, orig)) = lock(&self.forwarded).remove(&id_key(&id)) else { continue };
                let Some(b) = lock(&self.backends).get(&name).cloned() else { continue };
                msg["id"] = orig;
                self.deliver(&b, encode(&msg), None, false);
                continue;
            }
            if method == "initialize" {
                self.initialize(id, msg.get("params").cloned().unwrap_or_else(|| json!({})));
                continue;
            }
            if method == "notifications/cancelled" {
                let Some(req) = msg.pointer("/params/requestId") else { continue };
                let key = id_key(req);
                let target = lock(&self.calls).get(&key).map(|(n, _)| n.clone());
                if let Some(b) = target.and_then(|n| lock(&self.backends).get(&n).cloned()) {
                    if let Some(l) = lock(&b.st).live.as_mut() {
                        l.in_flight.remove(&key);
                    }
                    self.deliver(&b, raw, None, false);
                }
                continue;
            }
            if method.starts_with("notifications/") {
                if method != "notifications/initialized" {
                    // e.g. roots/list_changed: every running server should hear it.
                    for b in self.active() {
                        self.deliver(&b, raw.clone(), None, false);
                    }
                }
                continue;
            }
            let Some(id) = id else { continue };
            if method == "ping" {
                self.reply(&id, json!({}));
                continue;
            }
            if lock(&self.init_params).is_none() {
                self.reply_error(&id, -32002, "Server not initialized");
                continue;
            }
            if LIST_METHODS.iter().any(|(m, _, _)| *m == method) {
                if msg.pointer("/params/cursor").is_some_and(|c| !c.is_null()) {
                    self.reply_error(&id, -32602, "Invalid cursor: the hub returns whole lists");
                } else {
                    // Running servers may take a while to answer: keep reading the client meanwhile.
                    let hub = Arc::clone(self);
                    if self.sel.search && method == "tools/list" {
                        let servers: Vec<String> = self.active().iter().map(|b| b.prefix.clone()).collect();
                        self.reply(&id, search_tool_defs(&servers));
                    } else {
                        thread::spawn(move || hub.reply(&id, hub.merged(&method)));
                    }
                }
                continue;
            }
            if method == "logging/setLevel" {
                let level = msg.pointer("/params/level").cloned().unwrap_or(json!("info"));
                *lock(&self.log_level) = Some(level.clone());
                for b in self.active() {
                    let has_logging = lock(&b.st)
                        .cached
                        .as_ref()
                        .is_some_and(|c| c.pointer("/initialize/capabilities/logging").is_some());
                    if has_logging && b.is_live() {
                        let m = json!({"jsonrpc": "2.0", "id": self.new_id(INTERNAL), "method": method, "params": {"level": level}});
                        self.deliver(&b, encode(&m), None, false);
                    }
                }
                self.reply(&id, json!({}));
                continue;
            }
            if self.sel.search && method == "tools/call" {
                match msg.pointer("/params/name").and_then(Value::as_str) {
                    Some(LIST_TOOL) => {
                        let hub = Arc::clone(self);
                        thread::spawn(move || hub.list_call(&id, &msg));
                        continue;
                    }
                    Some(SEARCH_TOOL) => {
                        let hub = Arc::clone(self);
                        thread::spawn(move || hub.search_call(&id, &msg));
                        continue;
                    }
                    Some(CALL_TOOL) => {
                        let Some(name) =
                            msg.pointer("/params/arguments/name").and_then(Value::as_str).map(String::from)
                        else {
                            self.reply(&id, lifetime::text_result(&format!("{CALL_TOOL} needs `name`"), true));
                            continue;
                        };
                        let args = msg.pointer("/params/arguments/arguments").cloned().unwrap_or_else(|| json!({}));
                        let params = &mut msg["params"];
                        params["name"] = json!(name);
                        params["arguments"] = args;
                    }
                    _ => {}
                }
            }
            if method == "tools/call" && msg.pointer("/params/name").and_then(Value::as_str) == Some(lifetime::TOOL) {
                self.lifetime_call(&id, &msg);
                continue;
            }
            let mut params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
            let b = match self.route(&method, &mut params) {
                Ok(b) => b,
                Err(e) => {
                    let code = if e.starts_with("Method not found") { -32601 } else { -32602 };
                    self.reply_error(&id, code, &e);
                    continue;
                }
            };
            msg["params"] = params;
            let key = id_key(&id);
            lock(&self.calls).insert(key.clone(), (b.name.clone(), method));
            if !self.deliver(&b, encode(&msg), Some(key.clone()), true) {
                lock(&self.calls).remove(&key);
                self.reply_error(&id, -32603, "the MCP server exited before answering");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes() {
        assert_eq!(prefix_of("figcraft"), "figcraft");
        assert_eq!(prefix_of("my.server-2"), "my_server-2");
        assert_eq!(wrap_uri("a", "file:///x?y#z"), "mcp-lazy://a/file:///x?y#z");
        assert_eq!(unwrap_uri("mcp-lazy://a/file:///x?y#z"), Some(("a", "file:///x?y#z")));
        assert_eq!(unwrap_uri("file:///x"), None);
    }

    #[test]
    fn results_get_prefixed_uris() {
        let mut r = json!({"content": [
            {"type": "text", "text": "hi"},
            {"type": "resource_link", "uri": "x://1", "name": "1"},
            {"type": "resource", "resource": {"uri": "x://2", "text": ""}}
        ]});
        prefix_result("s", "tools/call", &mut r);
        assert_eq!(r["content"][1]["uri"], "mcp-lazy://s/x://1");
        assert_eq!(r["content"][2]["resource"]["uri"], "mcp-lazy://s/x://2");
        let mut r = json!({"contents": [{"uri": "x://3", "text": ""}]});
        prefix_result("s", "resources/read", &mut r);
        assert_eq!(r["contents"][0]["uri"], "mcp-lazy://s/x://3");
    }

    #[test]
    fn selection() {
        let s = Selection::from_header(r#" {"only":["a","b"],"except":["b"]}"#).unwrap();
        assert!(s.wants("a") && !s.wants("b") && !s.wants("c"));
        let all = Selection::from_header(" {\"only\":null,\"except\":[]}\n").unwrap();
        assert!(all.wants("anything"));
        assert_eq!(Selection::from_header("").unwrap(), Selection::default());
    }

    #[test]
    fn the_catalog_groups_tools_by_server() {
        let names = ["a__one", "a__two", "b__x", "c__x", "mcp_lazy_lifetime"];
        let tools: Vec<Value> = names.iter().map(|n| json!({"name": n, "description": "d"})).collect();
        assert_eq!(catalog(&tools), "- a: one, two\n- b, c: x\n- mcp-lazy: mcp_lazy_lifetime");
        let many: Vec<Value> = (0..2000).map(|i| json!({"name": format!("big__tool_number_{i}")})).collect();
        assert_eq!(catalog(&many), "- big: 2000 tools");
    }

    #[test]
    fn search_mode_is_a_flag() {
        let from = |args: &[&str]| Selection::from_args(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let s = from(&["--only", "a", "--search"]).unwrap();
        assert!(s.search && s.wants("a") && !s.wants("b"));
        assert!(!from(&[]).unwrap().search);
        assert!(from(&["--search=yes"]).is_err());
        let back = Selection::from_header(&s.to_json().to_string()).unwrap();
        assert_eq!(back, s);
        assert!(!Selection::from_header(r#"{"only":null,"except":[]}"#).unwrap().search, "older connectors");
    }

    #[test]
    fn search_ranks_tools_that_match_every_keyword_first() {
        let tools = vec![
            json!({"name": "mail__send", "description": "Send an email.", "inputSchema": {"type": "object"}, "annotations": {"title": "Send", "destructiveHint": false, "readOnlyHint": false}, "_meta": {}}),
            json!({"name": "mail__list", "description": "List emails in a folder.", "inputSchema": {"type": "object"}, "annotations": {"title": "List"}}),
            json!({"name": "chat__send", "description": "Send a chat message.", "inputSchema": {"type": "object"}}),
            json!({"name": "files__read", "description": "Read a file.", "inputSchema": {"type": "object"}}),
        ];
        let names = |v: Value| -> Vec<String> {
            v["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
        };
        assert_eq!(names(search_tools(&tools, "send email", None, 8)), ["mail__send", "chat__send", "mail__list"]);
        assert_eq!(names(search_tools(&tools, "send", Some("chat"), 8)), ["chat__send"]);
        assert_eq!(names(search_tools(&tools, "send", None, 1)), ["mail__send"]);
        assert_eq!(names(search_tools(&tools, "zzz", None, 8)), Vec::<String>::new());
        let found = search_tools(&tools, "MAIL send", None, 1);
        assert!(found["tools"][0].get("inputSchema").is_none(), "short: schemas come with names");
        assert_eq!(found["tools"][0]["annotations"], json!({"destructiveHint": false, "readOnlyHint": false}));
        assert!(found["tools"][0].get("_meta").is_none(), "only what choosing it needs");
        let list = search_tools(&tools, "list", None, 1);
        assert!(list["tools"][0].get("annotations").is_none(), "no hints, no annotations");
        let long = vec![json!({"name": "x__y", "description": format!("\n  {}\nsecond line", "w".repeat(300))})];
        let short = search_tools(&long, "y", None, 1)["tools"][0]["description"].as_str().unwrap().to_string();
        assert_eq!(short.chars().count(), SHORT_DESCRIPTION + 1, "{short}");
        assert!(short.ends_with('…'));
    }

    #[test]
    fn named_tools_come_in_full() {
        let tools = vec![
            json!({"name": "a__x", "description": "Line one.\nLine two.", "inputSchema": {"type": "object", "required": ["q"]}, "annotations": {"readOnlyHint": true}}),
        ];
        let v = describe_tools(&tools, &["a__x".into(), "a__nope".into()]);
        assert_eq!(v["tools"][0]["description"], "Line one.\nLine two.");
        assert_eq!(v["tools"][0]["inputSchema"]["required"], json!(["q"]));
        assert_eq!(v["tools"][0]["annotations"], json!({"readOnlyHint": true}));
        assert_eq!(v["unknown"], json!(["a__nope"]));
        assert!(v.get("next").is_none(), "{v}");

        // Past the budget the rest are named for another call.
        let big = |n: &str| json!({"name": n, "description": "d".repeat(DESCRIBE_BUDGET / 2)});
        let tools = vec![big("a__1"), big("a__2"), big("a__3")];
        let v = describe_tools(&tools, &["a__1".into(), "a__2".into(), "a__3".into()]);
        let got: Vec<&str> = v["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(got, ["a__1"]);
        assert!(v["next"].as_str().unwrap().contains("a__2, a__3"), "{v}");
        // One tool alone comes whatever its size.
        let huge = vec![json!({"name": "a__h", "description": "d".repeat(DESCRIBE_BUDGET * 2)})];
        assert_eq!(describe_tools(&huge, &["a__h".into()])["tools"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn selection_options_need_a_value() {
        let from = |args: &[&str]| Selection::from_args(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(from(&["--only"]).err().unwrap().starts_with("--only needs a value"));
        assert!(from(&["--only", "--except", "x"]).err().unwrap().starts_with("--only needs a value"));
        assert!(from(&["--only="]).err().unwrap().starts_with("--only needs a value"));
        assert!(from(&["--except", "--only=a"]).err().unwrap().starts_with("--except needs a value"));
        assert!(from(&["--except", ""]).err().unwrap().starts_with("--except needs a value"));
        assert!(from(&["--only", "a", "--except", "b"]).is_ok());
        assert!(from(&["--only=a", "--except=b"]).is_ok());
    }
}
