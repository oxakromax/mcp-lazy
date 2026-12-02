//! End-to-end: a real client process talks to `mcp-lazy connect`, which talks
//! to the daemon, which runs the fake server. Run with
//! `cargo test --features test-support`.
#![cfg(feature = "test-support")]

use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

const LAZY: &str = env!("CARGO_BIN_EXE_mcp-lazy");
const FAKE: &str = env!("CARGO_BIN_EXE_mcp-lazy-fake-server");

struct World {
    root: PathBuf,
    marker: PathBuf,
}

impl World {
    fn new(test: &str) -> World {
        let root = std::env::temp_dir().join(format!("mcpl-{}-{test}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for d in ["config/mcp-lazy", "cache", "run"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        let marker = root.join("starts");
        World { root, marker }
    }

    fn servers(&self, servers: Value) {
        fs::write(self.root.join("config/mcp-lazy/servers.json"), servers.to_string()).unwrap();
    }

    fn fake(&self, extra: Value) -> Value {
        let mut s = json!({"command": FAKE, "env": {"FAKE_MCP_MARKER": self.marker}});
        for (k, v) in extra.as_object().unwrap() {
            s[k] = v.clone();
        }
        s
    }

    fn starts(&self) -> usize {
        fs::read_to_string(&self.marker).map(|s| s.lines().count()).unwrap_or(0)
    }

    fn command(&self, name: &str) -> Command {
        let mut c = Command::new(LAZY);
        c.args(["connect", name])
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("XDG_RUNTIME_DIR", self.root.join("run"))
            .env("MCP_LAZY_DAEMON_IDLE", "1")
            .env("MCP_LAZY_UPDATE_CHECK", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        c
    }

    fn client(&self, name: &str) -> Client {
        let mut child = self.command(name).spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    if tx.send(v).is_err() {
                        break;
                    }
                }
            }
        });
        Client { child, stdin, rx, notes: Vec::new() }
    }

    fn log(&self) -> String {
        fs::read_to_string(self.root.join("cache/mcp-lazy/daemon.log")).unwrap_or_default()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        // The daemon exits by itself one second after its last connection.
        let sock = self.root.join("run/mcp-lazy.sock");
        let deadline = Instant::now() + Duration::from_secs(10);
        while sock.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(100));
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct Client {
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<Value>,
    notes: Vec<Value>,
}

impl Client {
    fn send(&mut self, v: Value) {
        writeln!(self.stdin, "{v}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let m = self.rx.recv_timeout(left).unwrap_or_else(|_| panic!("no answer to {method}"));
            if m.get("id") == Some(&json!(id)) {
                return m;
            }
            self.notes.push(m);
        }
    }

    fn init(&mut self) -> Value {
        let r = self.request(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}),
        );
        self.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        r
    }

    fn tool_names(&mut self, id: u64) -> Vec<String> {
        let r = self.request(id, "tools/list", json!({}));
        r["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
    }

    fn wait_note(&mut self, method: &str, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        loop {
            if self.notes.iter().any(|n| n["method"] == method) {
                return true;
            }
            match self.rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(m) => self.notes.push(m),
                Err(_) => return false,
            }
        }
    }

    fn close(mut self) {
        drop(self.stdin);
        let _ = self.child.wait();
    }
}

fn wait_until(within: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    f()
}

#[test]
fn lists_come_from_the_cache_and_the_server_starts_on_first_call() {
    let w = World::new("lazy");
    w.servers(json!({"fake": w.fake(json!({}))}));

    let mut a = w.client("fake");
    let init = a.init();
    assert_eq!(init["result"]["serverInfo"]["name"], "fake");
    assert_eq!(init["result"]["capabilities"]["tools"]["listChanged"], true);
    assert_eq!(a.tool_names(2), ["echo", "sleep"]);
    assert_eq!(w.starts(), 1, "only the probe ran");

    // A second session is served from the cache: nothing starts.
    let mut b = w.client("fake");
    b.init();
    assert_eq!(b.tool_names(2), ["echo", "sleep"]);
    assert_eq!(w.starts(), 1);

    let r = b.request(3, "tools/call", json!({"name": "echo", "arguments": {}}));
    assert!(r["result"]["content"][0]["text"].as_str().unwrap().starts_with("pid="));
    assert_eq!(w.starts(), 2, "the first call started b's own server");

    // Once live, requests go to the real server.
    assert_eq!(b.tool_names(4), ["echo", "sleep"]);
    assert_eq!(w.starts(), 2);
    a.close();
    b.close();
}

#[test]
fn idle_servers_stop_and_restart_but_long_calls_are_not_cut() {
    let w = World::new("idle");
    w.servers(json!({"fake": w.fake(json!({"idle_timeout": 1}))}));
    let mut c = w.client("fake");
    c.init();

    let first = c.request(2, "tools/call", json!({"name": "echo", "arguments": {}}));
    assert_eq!(w.starts(), 2);
    assert!(wait_until(Duration::from_secs(8), || w.log().contains("after 1s idle")), "{}", w.log());

    // A call slower than the idle timeout keeps its server alive.
    let slow = c.request(3, "tools/call", json!({"name": "sleep", "arguments": {"ms": 2500}}));
    assert!(slow.get("result").is_some(), "{slow}");
    assert_eq!(w.starts(), 3, "restarted for the call");
    assert_ne!(first["result"], slow["result"], "a new process answered");
    c.close();
}

#[test]
fn an_updated_server_is_announced_with_list_changed() {
    let w = World::new("update");
    w.servers(json!({"fake": w.fake(json!({"args": ["--tools", "one"]}))}));
    let mut c = w.client("fake");
    c.init();
    assert_eq!(c.tool_names(2), ["one"]);

    w.servers(json!({"fake": w.fake(json!({"args": ["--tools", "one,two"]}))}));
    assert!(c.wait_note("notifications/tools/list_changed", Duration::from_secs(10)), "{}", w.log());
    assert_eq!(c.tool_names(3), ["one", "two"]);
    c.close();
}

#[test]
fn an_unknown_server_fails_with_a_message() {
    let w = World::new("unknown");
    w.servers(json!({}));
    let out = w.command("nope").stdin(Stdio::null()).output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("closed the connection"), "{err}");
    assert!(w.log().contains("no server named \"nope\""), "{}", w.log());
}
