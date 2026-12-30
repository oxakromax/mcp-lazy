//! End-to-end: a real client process talks to `mcp-lazy connect`, which talks
//! to the daemon, which runs the fake server. Run with
//! `cargo test --features test-support`.
#![cfg(feature = "test-support")]

use serde_json::{Value, json};
use std::fs;
use std::io::Read;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

const LAZY: &str = env!("CARGO_BIN_EXE_mcp-lazy");
const FAKE: &str = env!("CARGO_BIN_EXE_mcp-lazy-fake-server");
const VERSION: &str = env!("CARGO_PKG_VERSION");

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

struct World {
    root: PathBuf,
    marker: PathBuf,
    /// Extra environment for every mcp-lazy process of this test.
    env: Vec<(String, String)>,
}

/// The file in `dir` with this extension: the daemon's files are named after servers.json.
fn file_in(dir: &Path, extension: &str) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    entries.flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == extension))
}

impl World {
    fn new(test: &str) -> World {
        // Keep labels short. With a macOS TMPDIR and a five-digit PID, a 17-byte
        // label can fill all 104 bytes of sun_path before the terminating NUL.
        let root = std::env::temp_dir().join(format!("mcpl-{}-{test}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for d in ["config/mcp-lazy", "cache", "run"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        // Whatever the umask: mcp-lazy refuses a runtime directory others can write to.
        #[cfg(unix)]
        fs::set_permissions(root.join("run"), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let marker = root.join("starts");
        World { root, marker, env: vec![("MCP_LAZY_NO_UPDATE_CHECK".into(), "1".into())] }
    }

    /// The same, over the loopback TCP transport that Windows uses.
    fn tcp(test: &str) -> World {
        let mut w = World::new(test);
        w.env.push(("MCP_LAZY_TRANSPORT".into(), "tcp".into()));
        w
    }

    fn set_env(&mut self, k: &str, v: impl Into<String>) {
        self.env.retain(|(name, _)| name != k);
        self.env.push((k.into(), v.into()));
    }

    /// `mcp-lazy ARGS` (from `exe`) in this world.
    fn lazy(&self, exe: &Path, args: &[&str]) -> Command {
        let mut c = Command::new(exe);
        c.args(args)
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("XDG_RUNTIME_DIR", self.root.join("run"))
            .env("HOME", &self.root)
            .env("USERPROFILE", &self.root)
            .env("MCP_LAZY_DAEMON_IDLE", "1")
            .env("MCP_LAZY_UPDATE_CHECK", "1")
            .env("MCP_LAZY_AUTO_IMPORT_CHECK", "1")
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        c
    }

    /// A raw connection to the daemon, the way `connect` makes it.
    fn raw(&self) -> Box<dyn ReadWrite> {
        let endpoint = self.endpoint().expect("the daemon is not running");
        if let Ok(text) = fs::read_to_string(&endpoint) {
            let (port, token) = text.trim().split_once(' ').unwrap();
            let mut s = TcpStream::connect(("127.0.0.1", port.parse::<u16>().unwrap())).unwrap();
            writeln!(s, "{token}").unwrap();
            return Box::new(s);
        }
        #[cfg(unix)]
        return Box::new(std::os::unix::net::UnixStream::connect(endpoint).unwrap());
        #[cfg(not(unix))]
        panic!("no endpoint file");
    }

    /// The daemon's socket or endpoint file, named after servers.json (`mcp-lazy-HASH`).
    fn endpoint(&self) -> Option<PathBuf> {
        let run = self.root.join("run");
        file_in(&run, "sock").or_else(|| file_in(&run, "endpoint"))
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

    /// A fake server that names itself `name` and counts its starts in its own file.
    fn named(&self, name: &str, tools: &str, extras: bool) -> Value {
        let mut args = vec!["--name", name, "--tools", tools];
        if extras {
            args.push("--extras");
        }
        json!({"command": FAKE, "args": args, "env": {"FAKE_MCP_MARKER": self.root.join(format!("starts-{name}"))}})
    }

    fn starts_of(&self, name: &str) -> usize {
        fs::read_to_string(self.root.join(format!("starts-{name}"))).map(|s| s.lines().count()).unwrap_or(0)
    }

    fn command(&self, name: &str) -> Command {
        self.command_with(&["connect", name])
    }

    fn command_with(&self, args: &[&str]) -> Command {
        self.lazy(Path::new(LAZY), args)
    }

    fn client(&self, name: &str) -> Client {
        self.spawn(self.command(name))
    }

    fn hub(&self, args: &[&str]) -> Client {
        let mut all = vec!["hub"];
        all.extend_from_slice(args);
        self.spawn(self.command_with(&all))
    }

    fn spawn(&self, mut command: Command) -> Client {
        let mut child = command.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Ok(v) = serde_json::from_str::<Value>(&line)
                    && tx.send(v).is_err()
                {
                    break;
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
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.endpoint().is_some() && Instant::now() < deadline {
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
        self.answer(id, method)
    }

    /// The answer to request `id`, sent earlier.
    fn answer(&mut self, id: u64, method: &str) -> Value {
        if let Some(i) = self.notes.iter().position(|m| m.get("id") == Some(&json!(id)) && m.get("method").is_none()) {
            return self.notes.remove(i);
        }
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
        self.init_with(json!({}))
    }

    fn init_with(&mut self, capabilities: Value) -> Value {
        let r = self.request(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": capabilities, "clientInfo": {"name": "t", "version": "1"}}),
        );
        self.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        r
    }

    /// The server's own tools: without `mcp_lazy_lifetime`, which mcp-lazy adds by default.
    fn tool_names(&mut self, id: u64) -> Vec<String> {
        self.all_tool_names(id).into_iter().filter(|t| t != "mcp_lazy_lifetime").collect()
    }

    fn all_tool_names(&mut self, id: u64) -> Vec<String> {
        let r = self.request(id, "tools/list", json!({}));
        r["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
    }

    fn call_text(&mut self, id: u64, tool: &str) -> String {
        let r = self.request(id, "tools/call", json!({"name": tool, "arguments": {}}));
        r["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{r}")).to_string()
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

    /// The next message with this method (a server request or a notification), if one comes.
    fn next_with(&mut self, method: &str, within: Duration) -> Option<Value> {
        if let Some(i) = self.notes.iter().position(|m| m["method"] == method) {
            return Some(self.notes.remove(i));
        }
        let deadline = Instant::now() + within;
        loop {
            let m = self.rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok()?;
            if m["method"] == method {
                return Some(m);
            }
            self.notes.push(m);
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
    lazy_start(World::new("lazy"));
}

#[cfg(unix)]
#[test]
fn the_tcp_transport_works_too() {
    lazy_start(World::tcp("lazy-tcp"));
}

fn lazy_start(w: World) {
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

/// Whether process `pid` still runs (a zombie waiting to be reaped does not count).
fn alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let out = Command::new("ps").args(["-o", "stat=", "-p", &pid.to_string()]).output().unwrap();
        let stat = String::from_utf8_lossy(&out.stdout);
        out.status.success() && !stat.trim().is_empty() && !stat.trim().starts_with('Z')
    }
    #[cfg(windows)]
    {
        let out =
            Command::new("tasklist").args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
    }
}

#[test]
fn closing_the_client_stops_its_server_and_the_processes_it_started() {
    let w = World::new("teardown");
    let children = w.root.join("children");
    // Like `npx` -> `node`: the server starts a child, and neither leaves when
    // stdin closes.
    w.servers(json!({"fake": w.fake(json!({"args": ["--child", children, "--ignore-eof"]}))}));
    let mut c = w.client("fake");
    c.init();
    let text = c.call_text(2, "echo");
    let server: u32 = text.split_whitespace().next().unwrap().trim_start_matches("pid=").parse().unwrap();
    let mut pids: Vec<u32> =
        fs::read_to_string(&children).unwrap().lines().map(|l| l.trim().parse().unwrap()).collect();
    assert_eq!(pids.len(), 2, "one child from the probe, one from the session");
    pids.push(server);
    assert!(alive(server), "the server runs while the client is open");
    c.close();
    let gone = wait_until(Duration::from_secs(15), || pids.iter().all(|p| !alive(*p)));
    let left: Vec<u32> = pids.iter().copied().filter(|p| alive(*p)).collect();
    assert!(gone, "still running after the client left: {left:?}\n{}", w.log());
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

#[test]
fn a_wrong_token_is_rejected() {
    let w = World::tcp("token");
    w.servers(json!({"fake": w.fake(json!({}))}));
    let mut c = w.client("fake");
    c.init();
    let text = fs::read_to_string(w.endpoint().unwrap()).unwrap();
    let port: u16 = text.split(' ').next().unwrap().parse().unwrap();
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    writeln!(s, "{}\nfake", "0".repeat(64)).unwrap();
    let mut buf = Vec::new();
    // The daemon closes the connection (a reset counts too) without answering.
    match s.read_to_end(&mut buf) {
        Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
            panic!("the daemon kept a connection with a wrong token open\n{}", w.log())
        }
        _ => assert!(buf.is_empty(), "{buf:?}"),
    }
    assert!(wait_until(Duration::from_secs(5), || w.log().contains("wrong token")), "{}", w.log());
    c.close();
}

#[test]
fn the_hub_routes_prefixed_tools_and_starts_each_server_on_its_first_call() {
    let w = World::new("hub-route");
    w.servers(json!({"a": w.named("a", "one,link", false), "b": w.named("b", "two", false)}));
    let mut c = w.hub(&[]);
    let init = c.init();
    assert_eq!(init["result"]["serverInfo"]["name"], "mcp-lazy-hub");
    assert_eq!(init["result"]["capabilities"]["tools"]["listChanged"], true);
    let instructions = init["result"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("## a\n\nfake server a"), "{instructions}");
    assert!(instructions.contains("## b\n\nfake server b"), "{instructions}");
    assert_eq!(c.tool_names(2), ["a__one", "a__link", "b__two"]);
    assert_eq!((w.starts_of("a"), w.starts_of("b")), (1, 1), "only the probes ran");

    let two = c.call_text(3, "b__two");
    assert!(two.contains("server=b tool=two"), "{two}");
    assert_eq!((w.starts_of("a"), w.starts_of("b")), (1, 2), "only b started");

    let one = c.call_text(4, "a__one");
    assert!(one.contains("server=a tool=one"), "{one}");
    assert_eq!((w.starts_of("a"), w.starts_of("b")), (2, 2));

    // A running server is reused.
    assert_eq!(c.call_text(5, "b__two"), two);
    assert_eq!(w.starts_of("b"), 2);

    // Resource links in results point back through the hub.
    let r = c.request(6, "tools/call", json!({"name": "a__link", "arguments": {}}));
    assert_eq!(r["result"]["content"][1]["uri"], "mcp-lazy://a/fake://a/doc", "{r}");

    let r = c.request(7, "tools/call", json!({"name": "zzz__one", "arguments": {}}));
    assert_eq!(r["error"]["code"], -32602, "{r}");
    c.close();
}

#[test]
fn a_retired_daemon_finishes_its_sessions_and_hands_over() {
    let w = World::new("retire");
    w.servers(json!({"fake": w.fake(json!({}))}));
    let mut a = w.client("fake");
    a.init();

    let mut r = w.raw();
    writeln!(r, "@retire").unwrap();
    let mut answer = String::new();
    r.read_to_string(&mut answer).unwrap();
    assert_eq!(answer.trim(), "ok");

    // The open session keeps working on the old daemon...
    let call = a.request(2, "tools/call", json!({"name": "echo", "arguments": {}}));
    assert!(call.get("result").is_some(), "{call}");
    // ...while a new client gets a new daemon.
    let mut b = w.client("fake");
    b.init();
    assert_eq!(b.tool_names(2), ["echo", "sleep"]);
    assert_eq!(w.log().matches("listening on").count(), 2, "{}", w.log());
    a.close();
    assert!(wait_until(Duration::from_secs(5), || w.log().contains("retired; the last session ended")), "{}", w.log());
    // The old daemon left the new one's endpoint alone: a later client finds it.
    thread::sleep(Duration::from_millis(1500));
    let mut c = w.client("fake");
    c.init();
    assert_eq!(w.log().matches("listening on").count(), 2, "{}", w.log());
    c.close();
    b.close();
}

// ---- update ----------------------------------------------------------------

fn asset() -> String {
    format!("mcp-lazy-{}-{}{}", std::env::consts::OS, std::env::consts::ARCH, std::env::consts::EXE_SUFFIX)
}

fn file_url(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    if s.starts_with('/') { format!("file://{s}") } else { format!("file:///{s}") }
}

fn b64(data: &[u8]) -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n =
            (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            out.push(if i <= c.len() { A[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

/// A minisign key for the tests: (public key line, signer).
struct TestKey(ed25519_dalek::SigningKey);

impl TestKey {
    const ID: [u8; 8] = *b"mcplazy!";

    fn new() -> TestKey {
        TestKey(ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]))
    }

    fn public(&self) -> String {
        let mut b = b"Ed".to_vec();
        b.extend(Self::ID);
        b.extend(self.0.verifying_key().to_bytes());
        b64(&b)
    }

    /// A minisign (prehashed) signature file for `data`.
    fn sign(&self, data: &[u8], trusted: &str) -> String {
        use blake2::Digest;
        use ed25519_dalek::Signer;
        let sig = self.0.sign(&blake2::Blake2b512::digest(data)).to_bytes();
        let mut line = b"ED".to_vec();
        line.extend(Self::ID);
        line.extend(sig);
        let mut global = sig.to_vec();
        global.extend(trusted.as_bytes());
        let global = self.0.sign(&global).to_bytes();
        format!("untrusted comment: test\n{}\ntrusted comment: {trusted}\n{}\n", b64(&line), b64(&global))
    }
}

/// A fake GitHub release of `tag` whose binary for this platform is `payload`.
fn fake_release(w: &World, tag: &str, payload: &Path, sums: Option<&str>, signed_for: &str) -> PathBuf {
    use sha2::Digest;
    let rel = w.root.join("release");
    fs::create_dir_all(rel.join("api/releases/tags")).unwrap();
    let bin = rel.join("binary");
    fs::copy(payload, &bin).unwrap();
    let hash: String = sha2::Sha256::digest(fs::read(&bin).unwrap()).iter().map(|b| format!("{b:02x}")).collect();
    let real = format!("{hash}  {}\n", asset());
    let key = TestKey::new();
    // The signature always covers the real sums; `sums` replaces the file after signing.
    fs::write(rel.join("SHA256SUMS.minisig"), key.sign(real.as_bytes(), signed_for)).unwrap();
    fs::write(rel.join("SHA256SUMS"), sums.unwrap_or(&real)).unwrap();
    let asset_entry = |name: &str, p: &Path| json!({"name": name, "browser_download_url": file_url(p)});
    let release = json!({"tag_name": tag, "assets": [
        asset_entry(&asset(), &bin),
        asset_entry("SHA256SUMS", &rel.join("SHA256SUMS")),
        asset_entry("SHA256SUMS.minisig", &rel.join("SHA256SUMS.minisig")),
    ]});
    fs::write(rel.join("api/releases/tags").join(tag), release.to_string()).unwrap();
    fs::write(rel.join("api/releases/latest"), release.to_string()).unwrap();
    rel.join("api")
}

/// A copy of mcp-lazy in its own directory, to be updated in place.
fn installed(w: &World) -> PathBuf {
    let dir = w.root.join("bin");
    fs::create_dir_all(&dir).unwrap();
    let exe = dir.join(format!("mcp-lazy{}", std::env::consts::EXE_SUFFIX));
    fs::copy(LAZY, &exe).unwrap();
    exe
}

fn update_world(test: &str, sums: Option<&str>, signed_for: Option<&str>) -> (World, PathBuf) {
    let mut w = World::new(test);
    let tag = format!("v{VERSION}");
    let api = fake_release(&w, &tag, Path::new(LAZY), sums, signed_for.unwrap_or(&format!("mcp-lazy {tag}")));
    w.set_env("MCP_LAZY_UPDATE_API", file_url(&api));
    w.set_env("MCP_LAZY_UPDATE_PUBKEY", TestKey::new().public());
    let exe = installed(&w);
    (w, exe)
}

fn run(c: &mut Command) -> (bool, String) {
    let out = c.stdin(Stdio::null()).output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    (out.status.success(), text)
}

#[test]
fn update_installs_a_signed_release_over_the_running_binary() {
    let (w, exe) = update_world("update-ok", None, None);
    w.servers(json!({"fake": w.fake(json!({}))}));
    let mut a = w.client("fake");
    a.init();
    let before = fs::metadata(&exe).unwrap().modified().unwrap();
    thread::sleep(Duration::from_millis(1100));

    let tag = format!("v{VERSION}");
    let (ok, text) = run(&mut w.lazy(&exe, &["update", "--version", &tag, "--force"]));
    assert!(ok, "{text}");
    assert!(text.contains(&format!("installed {tag}")), "{text}");
    assert!(text.contains("hand over"), "{text}");
    assert!(fs::metadata(&exe).unwrap().modified().unwrap() > before, "the file was replaced");
    let (ok, text) = run(&mut w.lazy(&exe, &["--version"]));
    assert!(ok && text.trim() == format!("mcp-lazy {VERSION}"), "{text}");

    // Without --force, the same version is left alone.
    let (ok, text) = run(&mut w.lazy(&exe, &["update", "--version", &tag]));
    assert!(ok && text.contains("up to date"), "{text}");
    let (ok, text) = run(&mut w.lazy(&exe, &["update", "--check"]));
    assert!(ok && text.contains("up to date"), "{text}");

    // The session that was open survives the hand-over.
    let call = a.request(2, "tools/call", json!({"name": "echo", "arguments": {}}));
    assert!(call.get("result").is_some(), "{call}");
    a.close();
}

fn rejected(test: &str, sums: Option<&str>, signed_for: Option<&str>, expect: &str) {
    let (w, exe) = update_world(test, sums, signed_for);
    let original = fs::read(&exe).unwrap();
    let (ok, text) = run(&mut w.lazy(&exe, &["update", "--version", &format!("v{VERSION}"), "--force"]));
    assert!(!ok, "{text}");
    assert!(text.contains(expect), "{text}");
    assert!(fs::read(&exe).unwrap() == original, "the installed binary is untouched");
    let leftovers: Vec<_> = fs::read_dir(exe.parent().unwrap()).unwrap().flatten().map(|e| e.file_name()).collect();
    assert_eq!(leftovers.len(), 1, "{leftovers:?}");
}

#[test]
fn update_rejects_sums_not_signed_by_the_release_key() {
    let forged = format!("{}  {}\n", "0".repeat(64), asset());
    rejected("update-forged", Some(&forged), None, "not signed by the release key");
}

#[test]
fn update_rejects_a_signature_made_for_another_release() {
    rejected("update-replay", None, Some("mcp-lazy v0.0.1"), "was signed for");
}

#[test]
fn connect_mentions_a_newer_release_once_a_day() {
    let mut w = World::new("notice");
    let api = fake_release(&w, "v99.0.0", Path::new(FAKE), None, "mcp-lazy v99.0.0");
    w.set_env("MCP_LAZY_UPDATE_API", file_url(&api));
    w.env.retain(|(k, _)| k != "MCP_LAZY_NO_UPDATE_CHECK");
    w.servers(json!({"fake": w.fake(json!({}))}));
    let mut c = w.client("fake");
    c.init();
    assert!(wait_until(Duration::from_secs(10), || w.log().contains("v99.0.0 is available")), "{}", w.log());
    c.close();

    // The next connect the same day does not check again.
    let mut d = w.client("fake");
    d.init();
    thread::sleep(Duration::from_millis(500));
    d.close();
    assert_eq!(w.log().matches("is available").count(), 1, "{}", w.log());
}

#[test]
fn the_hub_prefixes_prompts_and_resources() {
    let w = World::new("hub-extras");
    w.servers(json!({"a": w.named("a", "one", true), "b": w.named("b", "two", false)}));
    let mut c = w.hub(&[]);
    c.init();

    let r = c.request(2, "prompts/list", json!({}));
    let names: Vec<&str> =
        r["result"]["prompts"].as_array().unwrap().iter().map(|p| p["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["a__greet"]);
    let r = c.request(3, "resources/list", json!({}));
    assert_eq!(r["result"]["resources"][0]["uri"], "mcp-lazy://a/fake://a/doc", "{r}");
    let r = c.request(4, "resources/templates/list", json!({}));
    assert_eq!(r["result"]["resourceTemplates"][0]["uriTemplate"], "mcp-lazy://a/fake://a/item/{id}", "{r}");
    assert_eq!(w.starts_of("a"), 1, "lists come from the cache");

    let r = c.request(5, "resources/read", json!({"uri": "mcp-lazy://a/fake://a/item/7"}));
    assert_eq!(r["result"]["contents"][0]["uri"], "mcp-lazy://a/fake://a/item/7", "{r}");
    assert_eq!(r["result"]["contents"][0]["text"], "read fake://a/item/7", "the server saw its own URI");
    assert_eq!(w.starts_of("a"), 2);

    let r = c.request(6, "prompts/get", json!({"name": "a__greet"}));
    assert_eq!(r["result"]["messages"][0]["content"]["text"], "hello from a", "{r}");
    assert_eq!(r["result"]["messages"][1]["content"]["uri"], "mcp-lazy://a/fake://a/doc");
    assert_eq!(w.starts_of("b"), 1, "b never started");
    c.close();
}

#[test]
fn the_search_hub_offers_three_tools_that_find_and_call_the_others() {
    let w = World::new("hub-search");
    w.servers(json!({"a": w.named("a", "one,link", false), "b": w.named("b", "two", false)}));
    let mut c = w.hub(&["--search"]);
    let init = c.init();
    assert_eq!(init["result"]["capabilities"]["tools"]["listChanged"], true);
    let instructions = init["result"]["instructions"].as_str().unwrap();
    assert!(
        instructions.contains("`search_tools`") && instructions.contains("## a\n\nfake server a"),
        "{instructions}"
    );
    let r = c.request(2, "tools/list", json!({}));
    let names: Vec<&str> =
        r["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["list_tools", "search_tools", "call_tool"]);
    assert_eq!(r["result"]["tools"][1]["inputSchema"]["properties"]["server"]["enum"], json!(["a", "b"]));

    let r = c.request(20, "tools/call", json!({"name": "list_tools", "arguments": {}}));
    let text = r["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{r}"));
    assert!(text.contains("- a: one, link\n- b: two"), "{text}");
    let r = c.request(21, "tools/call", json!({"name": "list_tools", "arguments": {"server": "b"}}));
    let text = r["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.ends_with("\n- b: two"), "{text}");
    assert_eq!((w.starts_of("a"), w.starts_of("b")), (1, 1), "only the probes ran");

    let r = c.request(3, "tools/call", json!({"name": "search_tools", "arguments": {"query": "two"}}));
    let text = r["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{r}"));
    let found: Value = serde_json::from_str(text).unwrap();
    assert_eq!(found["tools"][0]["name"], "b__two", "{text}");
    assert!(found["tools"][0].get("inputSchema").is_none(), "short: {text}");
    assert!(found["next"].as_str().unwrap().contains("names=[...]"), "{text}");
    let r = c.request(30, "tools/call", json!({"name": "search_tools", "arguments": {"names": ["b__two", "b__zzz"]}}));
    let found: Value = serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(found["tools"][0]["inputSchema"].is_object(), "{found}");
    assert_eq!(found["unknown"], json!(["b__zzz"]));

    // No query and no names: the same as list_tools.
    let r = c.request(4, "tools/call", json!({"name": "search_tools", "arguments": {"query": "", "server": "a"}}));
    assert!(r["result"]["content"][0]["text"].as_str().unwrap().ends_with("\n- a: one, link"), "{r}");

    let r = c.request(5, "tools/call", json!({"name": "search_tools", "arguments": {"query": "nothing-like-this"}}));
    assert!(r["result"]["content"][0]["text"].as_str().unwrap().starts_with("No tool matches"), "{r}");

    let r = c.request(6, "tools/call", json!({"name": "call_tool", "arguments": {"name": "b__two", "arguments": {}}}));
    let text = r["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{r}"));
    assert!(text.contains("server=b tool=two"), "{text}");
    assert_eq!((w.starts_of("a"), w.starts_of("b")), (1, 2), "only b started");

    let r = c.request(7, "tools/call", json!({"name": "call_tool", "arguments": {"name": "a__link"}}));
    assert_eq!(r["result"]["content"][1]["uri"], "mcp-lazy://a/fake://a/doc", "{r}");

    let r = c.request(8, "tools/call", json!({"name": "call_tool", "arguments": {}}));
    assert_eq!(r["result"]["isError"], true, "{r}");
    let r = c.request(9, "tools/call", json!({"name": "call_tool", "arguments": {"name": "zzz__one"}}));
    assert_eq!(r["error"]["code"], -32602, "{r}");
    c.close();
}

#[test]
fn the_search_hub_answers_initialize_without_waiting_for_slow_probes() {
    let w = World::new("hub-search-slow");
    let mut slow = w.named("slow", "late", false);
    slow["args"].as_array_mut().unwrap().extend([json!("--slow-start"), json!("4000")]);
    w.servers(json!({
        "broken": {"command": "/no/such/mcp-server"},
        "fast": w.named("fast", "quick", false),
        "slow": slow
    }));
    let mut c = w.hub(&["--search"]);
    let t = Instant::now();
    c.init();
    let r = c.request(2, "tools/list", json!({}));
    assert!(t.elapsed() < Duration::from_millis(3500), "took {:?}", t.elapsed());
    assert_eq!(
        r["result"]["tools"][1]["inputSchema"]["properties"]["server"]["enum"],
        json!(["broken", "fast", "slow"])
    );
    // A search waits for the server that is still being probed.
    let r = c.request(3, "tools/call", json!({"name": "search_tools", "arguments": {"query": "late"}}));
    let text = r["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{r}"));
    assert!(text.contains("slow__late"), "{text}");
    // A server that did not start is named, so the agent does not take it for absent.
    let r = c.request(4, "tools/call", json!({"name": "list_tools", "arguments": {}}));
    let text = r["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{r}"));
    assert!(text.contains("- fast: quick\n- slow: late"), "{text}");
    assert!(text.contains("\nNot available now (the hub tries again later):\n- broken: failed to start: "), "{text}");
    let r = c.request(5, "tools/call", json!({"name": "list_tools", "arguments": {"server": "fast"}}));
    assert!(!r["result"]["content"][0]["text"].as_str().unwrap().contains("broken"), "{r}");
    c.close();
}

#[test]
fn the_hub_offers_only_the_servers_asked_for() {
    let w = World::new("hub-only");
    w.servers(json!({
        "a": w.named("a", "one", false),
        "b": w.named("b", "two", false),
        "c": w.named("c", "three", false)
    }));
    let mut only = w.hub(&["--only", "a,b", "--except=b"]);
    only.init();
    assert_eq!(only.tool_names(2), ["a__one"]);
    only.close();
}

#[test]
fn the_hub_announces_added_and_removed_servers() {
    let w = World::new("hub-hot");
    w.servers(json!({"a": w.named("a", "one", false)}));
    let mut c = w.hub(&[]);
    c.init();
    assert_eq!(c.tool_names(2), ["a__one"]);
    // a is running when b arrives: adding a server does not need it to stop.
    assert!(c.call_text(3, "a__one").contains("server=a"));

    w.servers(json!({"a": w.named("a", "one", false), "b": w.named("b", "two", false)}));
    assert!(c.wait_note("notifications/tools/list_changed", Duration::from_secs(10)), "{}", w.log());
    assert_eq!(c.tool_names(4), ["a__one", "b__two"]);
    assert!(c.call_text(5, "b__two").contains("server=b tool=two"));

    c.notes.clear();
    w.servers(json!({"b": w.named("b", "two", false)}));
    assert!(c.wait_note("notifications/tools/list_changed", Duration::from_secs(10)), "{}", w.log());
    assert_eq!(c.tool_names(6), ["b__two"]);
    let r = c.request(7, "tools/call", json!({"name": "a__one", "arguments": {}}));
    assert!(r.get("error").is_some(), "{r}");
    assert!(
        wait_until(Duration::from_secs(5), || w.log().contains("a: stopping the real server (no longer offered)")),
        "{}",
        w.log()
    );
    c.close();
}

// ---------------------------------------------------------------------------
// run, secrets, errors, status, warmup

fn init_params() -> Value {
    json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}})
}

#[test]
fn run_wraps_a_command_without_servers_json_and_passes_the_client_env() {
    let w = World::new("run");
    w.servers(json!({}));
    // The marker path is only in the client's environment: if the server
    // writes it, the client's env reached the real server.
    let mut cmd = w.command_with(&["run", "--", FAKE, "--tools", "alpha"]);
    cmd.env("FAKE_MCP_MARKER", &w.marker);
    let mut c = w.spawn(cmd);
    c.init();
    assert_eq!(c.tool_names(2), ["alpha"]);
    assert_eq!(w.starts(), 1, "only the probe ran");
    let r = c.request(3, "tools/call", json!({"name": "alpha", "arguments": {}}));
    assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("tool=alpha"), "{r}");
    assert_eq!(w.starts(), 2);
    c.close();

    // A second session reuses the cache although its environment differs.
    let mut cmd = w.command_with(&["run", "--", FAKE, "--tools", "alpha"]);
    cmd.env("FAKE_MCP_MARKER", &w.marker).env("SOMETHING_ELSE", "1");
    let mut c = w.spawn(cmd);
    c.init();
    assert_eq!(c.tool_names(2), ["alpha"]);
    assert_eq!(w.starts(), 2, "served from the cache");
    c.close();
}

#[test]
fn secrets_expand_from_env_and_files() {
    let w = World::new("secrets");
    let secret = w.root.join("marker-path");
    fs::write(&secret, format!("{}\n", w.marker.display())).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();
    }
    w.servers(json!({
        "fake": {
            "command": FAKE,
            "args": ["--tools", "${FAKE_TOOLS}"],
            "env": {"FAKE_MCP_MARKER": format!("{{file:{}}}", secret.display())}
        },
        "broken": {"command": FAKE, "args": ["--tools", "${NOT_SET_ANYWHERE}"]}
    }));
    // The daemon inherits the environment of the client that starts it.
    let mut cmd = w.command("fake");
    cmd.env("FAKE_TOOLS", "from_env");
    let mut c = w.spawn(cmd);
    c.init();
    assert_eq!(c.tool_names(2), ["from_env"]);
    assert_eq!(w.starts(), 1, "the marker path came from the file");

    let mut b = w.client("broken");
    let r = b.request(1, "initialize", init_params());
    let msg = r["error"]["message"].as_str().unwrap_or_default();
    assert!(msg.contains("NOT_SET_ANYWHERE is not set"), "{r}");
    assert!(msg.contains("Hint:"), "{r}");
    c.close();
    b.close();
}

#[test]
fn disabled_stderr_capture_keeps_diagnostics_out_of_logs_and_replies() {
    let w = World::new("quiet");
    w.servers(json!({
        "quiet": w.fake(json!({"args": ["--crash", "invalid token: private-diagnostic"], "capture_stderr": false}))
    }));
    let mut c = w.client("quiet");
    let r = c.request(1, "initialize", init_params());
    assert_eq!(w.starts(), 1);
    assert!(r["error"]["message"].as_str().unwrap().contains("the server closed its output"), "{r}");
    assert!(!r.to_string().contains("authentication failed"), "{r}");
    assert!(!r.to_string().contains("private-diagnostic"), "{r}");
    c.close();
    assert!(!w.log().contains("private-diagnostic"), "{}", w.log());
}

#[test]
fn a_crashing_server_reports_its_stderr_and_a_hint() {
    let w = World::new("crash");
    w.servers(json!({
        "crashy": {"command": FAKE, "args": ["--crash", "ModuleNotFoundError: No module named 'flux'"]},
        "missing": {"command": "/nonexistent/mcp-server"}
    }));
    let mut c = w.client("crashy");
    let r = c.request(1, "initialize", init_params());
    let msg = r["error"]["message"].as_str().unwrap_or_default();
    assert!(msg.contains("No module named 'flux'"), "{r}");
    assert!(msg.contains("dependencies"), "{r}");
    c.close();

    let mut m = w.client("missing");
    let r = m.request(1, "initialize", init_params());
    let msg = r["error"]["message"].as_str().unwrap_or_default();
    assert!(msg.contains("/nonexistent/mcp-server"), "{r}");
    assert!(msg.contains("not found"), "{r}");
    m.close();
    assert!(w.log().contains("[crashy] ModuleNotFoundError"), "{}", w.log());
}

#[test]
fn status_lists_sessions_and_running_servers() {
    let w = World::new("status");
    w.servers(json!({"one": w.named("one", "a", false), "two": w.named("two", "b", false)}));
    let mut one = w.client("one");
    one.init();
    let mut two = w.client("two");
    two.init();
    one.request(2, "tools/call", json!({"name": "a", "arguments": {}}));

    let out = w.command_with(&["status", "--json"]).stdin(Stdio::null()).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let sessions = v["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2, "{v}");
    let by = |n: &str| sessions.iter().find(|s| s["name"] == n).unwrap().clone();
    assert_eq!(by("one")["state"], "running");
    assert!(by("one")["pid"].as_u64().unwrap() > 0);
    assert_eq!(by("two")["state"], "sleeping");

    let table = w.command_with(&["status"]).stdin(Stdio::null()).output().unwrap();
    let text = String::from_utf8_lossy(&table.stdout);
    assert!(text.contains("1 of 2 servers running"), "{text}");
    one.close();
    two.close();
}

#[test]
fn warmup_fills_the_cache_before_any_client() {
    let w = World::new("warmup");
    w.servers(json!({"fake": w.fake(json!({}))}));
    let out = w.command_with(&["warmup"]).stdin(Stdio::null()).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && text.contains("fake: 2 tools") && text.contains("probed"), "{text}");
    assert_eq!(w.starts(), 1);
    let again = w.command_with(&["warmup"]).stdin(Stdio::null()).output().unwrap();
    assert!(String::from_utf8_lossy(&again.stdout).contains("already cached"));

    let mut c = w.client("fake");
    c.init();
    assert_eq!(c.tool_names(2), ["echo", "sleep"]);
    assert_eq!(w.starts(), 1, "the client was served from the warmed cache");
    c.close();
}

// ---------------------------------------------------------------------------
// lifetime tool and keep/stop

fn call_lifetime(c: &mut Client, id: u64, args: Value) -> (String, bool) {
    let r = c.request(id, "tools/call", json!({"name": "mcp_lazy_lifetime", "arguments": args}));
    let text = r["result"]["content"][0]["text"].as_str().unwrap_or_default().to_string();
    (text, r["result"]["isError"] == true)
}

#[test]
fn the_lifetime_tool_extends_and_stops_a_server() {
    let w = World::new("lifetime");
    let mut plain = w.named("plain", "x", false);
    plain["lifetime_tool"] = json!(false);
    w.servers(json!({"fake": w.fake(json!({"idle_timeout": 1})), "plain": plain}));
    let mut c = w.client("fake");
    let init = c.init();
    assert!(init["result"]["instructions"].as_str().unwrap().contains("mcp_lazy_lifetime"), "{init}");
    assert_eq!(c.all_tool_names(2), ["echo", "sleep", "mcp_lazy_lifetime"], "on by default");

    c.request(3, "tools/call", json!({"name": "echo", "arguments": {}}));
    assert_eq!(w.starts(), 2);
    // While live, the real server's own tools/list also gets the tool.
    assert_eq!(c.all_tool_names(4), ["echo", "sleep", "mcp_lazy_lifetime"]);

    let (text, err) = call_lifetime(&mut c, 5, json!({"action": "extend", "minutes": 1}));
    assert!(!err && text.contains("kept up"), "{text}");
    thread::sleep(Duration::from_millis(2500));
    assert!(!w.log().contains("after 1s idle"), "the extension should hold off the idle stop: {}", w.log());
    let (text, _) = call_lifetime(&mut c, 6, json!({"action": "status"}));
    assert!(text.contains("is running"), "{text}");

    let (text, err) = call_lifetime(&mut c, 7, json!({"action": "stop"}));
    assert!(!err && text.contains("stopped"), "{text}");
    assert!(w.log().contains("stopping the real server on request"));
    let (text, _) = call_lifetime(&mut c, 8, json!({"action": "status"}));
    assert!(text.contains("not running"), "{text}");
    c.request(9, "tools/call", json!({"name": "echo", "arguments": {}}));
    assert_eq!(w.starts(), 3, "the next call started it again");

    let (text, err) = call_lifetime(&mut c, 10, json!({"action": "extend", "minutes": 9999}));
    assert!(err && text.contains("between 1 and 240"), "{text}");

    // `"lifetime_tool": false` turns it off.
    let mut p = w.client("plain");
    let init = p.init();
    assert!(!init["result"]["instructions"].as_str().unwrap_or("").contains("mcp_lazy_lifetime"), "{init}");
    assert_eq!(p.all_tool_names(2), ["x"]);
    c.close();
    p.close();
}

#[test]
fn the_hub_offers_one_lifetime_tool_for_the_servers_that_enable_it() {
    let w = World::new("hublife");
    let mut two = w.named("two", "b", false);
    two["lifetime_tool"] = json!(false);
    w.servers(json!({"one": w.named("one", "a", false), "two": two}));
    let mut h = w.hub(&[]);
    let init = h.init();
    assert!(
        init["result"]["instructions"].as_str().unwrap().contains("For one, use the `mcp_lazy_lifetime`"),
        "{init}"
    );
    let r = h.request(2, "tools/list", json!({}));
    let tool = r["result"]["tools"].as_array().unwrap().iter().find(|t| t["name"] == "mcp_lazy_lifetime").cloned();
    let tool = tool.expect("the hub lists the lifetime tool");
    assert_eq!(tool["inputSchema"]["properties"]["server"]["enum"], json!(["one"]));

    let (text, err) = call_lifetime(&mut h, 3, json!({"server": "two", "action": "status"}));
    assert!(err && text.contains("must be one of: one"), "{text}");
    let (text, err) = call_lifetime(&mut h, 4, json!({"server": "one", "action": "extend", "minutes": 5}));
    assert!(!err && text.contains("kept up"), "{text}");
    h.close();
}

#[test]
fn turning_the_lifetime_tool_on_and_off_is_announced() {
    let w = World::new("lifehot");
    w.servers(json!({"fake": w.fake(json!({"lifetime_tool": false}))}));
    let mut c = w.client("fake");
    c.init();
    assert_eq!(c.all_tool_names(2), ["echo", "sleep"]);

    c.notes.clear();
    w.servers(json!({"fake": w.fake(json!({"lifetime_tool": true}))}));
    assert!(c.wait_note("notifications/tools/list_changed", Duration::from_secs(10)), "{}", w.log());
    assert_eq!(c.all_tool_names(3), ["echo", "sleep", "mcp_lazy_lifetime"]);
    let (text, err) = call_lifetime(&mut c, 4, json!({"action": "status"}));
    assert!(!err && text.contains("not running"), "{text}");

    c.notes.clear();
    w.servers(json!({"fake": w.fake(json!({"lifetime_tool": false}))}));
    assert!(c.wait_note("notifications/tools/list_changed", Duration::from_secs(10)), "{}", w.log());
    assert_eq!(c.all_tool_names(5), ["echo", "sleep"]);
    c.close();
}

#[test]
fn the_hub_announces_changes_to_its_lifetime_tool() {
    let w = World::new("hublifehot");
    let with = |name: &str, tools: &str, on: bool| {
        let mut s = w.named(name, tools, false);
        s["lifetime_tool"] = json!(on);
        s
    };
    let lifetime_enum = |c: &mut Client, id: u64| {
        let r = c.request(id, "tools/list", json!({}));
        let tools = r["result"]["tools"].as_array().unwrap().clone();
        tools
            .iter()
            .find(|t| t["name"] == "mcp_lazy_lifetime")
            .map(|t| t["inputSchema"]["properties"]["server"]["enum"].clone())
    };
    w.servers(json!({"one": with("one", "a", false), "two": with("two", "b", false)}));
    let mut h = w.hub(&[]);
    h.init();
    assert_eq!(lifetime_enum(&mut h, 2), None);

    // Turned on for one server.
    h.notes.clear();
    w.servers(json!({"one": with("one", "a", true), "two": with("two", "b", false)}));
    assert!(h.wait_note("notifications/tools/list_changed", Duration::from_secs(10)), "{}", w.log());
    assert_eq!(lifetime_enum(&mut h, 3), Some(json!(["one"])));

    // Another server joins its `server` enum.
    h.notes.clear();
    w.servers(json!({"one": with("one", "a", true), "two": with("two", "b", true)}));
    assert!(h.wait_note("notifications/tools/list_changed", Duration::from_secs(10)), "{}", w.log());
    assert_eq!(lifetime_enum(&mut h, 4), Some(json!(["one", "two"])));

    // Turned off everywhere: the tool goes away.
    h.notes.clear();
    w.servers(json!({"one": with("one", "a", false), "two": with("two", "b", false)}));
    assert!(h.wait_note("notifications/tools/list_changed", Duration::from_secs(10)), "{}", w.log());
    assert_eq!(lifetime_enum(&mut h, 5), None);
    assert_eq!(h.tool_names(6), ["one__a", "two__b"]);
    h.close();
}

#[test]
fn keep_and_stop_from_the_terminal() {
    let w = World::new("keepstop");
    w.servers(json!({"fake": w.fake(json!({"idle_timeout": 1}))}));
    let mut c = w.client("fake");
    c.init();
    c.request(2, "tools/call", json!({"name": "echo", "arguments": {}}));

    let out = w.command_with(&["keep", "fake", "2m"]).stdin(Stdio::null()).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    thread::sleep(Duration::from_millis(2500));
    let state = |w: &World| {
        let out = w.command_with(&["status", "--json"]).stdin(Stdio::null()).output().unwrap();
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        v["sessions"][0]["state"].as_str().unwrap_or_default().to_string()
    };
    assert_eq!(state(&w), "running", "kept past its 1s idle timeout");

    let out = w.command_with(&["stop", "fake"]).stdin(Stdio::null()).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("stopped"), "{}", String::from_utf8_lossy(&out.stdout));
    assert_eq!(state(&w), "sleeping");

    let none = w.command_with(&["stop", "nobody"]).stdin(Stdio::null()).output().unwrap();
    assert!(!none.status.success());
    assert!(String::from_utf8_lossy(&none.stderr).contains("no open session uses"));
    c.close();
}

// ---------------------------------------------------------------------------
// importing from Gemini CLI and opencode, and auto-import

fn read(path: &std::path::Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn import_from_gemini_and_opencode() {
    let w = World::new("importers");
    w.servers(json!({}));
    let gemini = w.root.join("gemini-settings.json");
    fs::write(
        &gemini,
        json!({
            "theme": "dark",
            "mcpServers": {
                "local": {"command": FAKE, "args": ["--tools", "g"], "env": {"TOKEN": "$MY_TOKEN"}, "trust": true},
                "remote": {"httpUrl": "https://example.com/mcp"}
            }
        })
        .to_string(),
    )
    .unwrap();
    let out = w.command_with(&["import", "gemini", "--write", "--file", gemini.to_str().unwrap()]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && text.contains("move  local") && text.contains("skip  remote"), "{text}");
    let g = read(&gemini);
    assert_eq!(g["theme"], "dark");
    assert_eq!(g["mcpServers"]["local"], json!({"command": LAZY, "args": ["connect", "local"], "trust": true}));
    assert_eq!(g["mcpServers"]["remote"], json!({"httpUrl": "https://example.com/mcp"}));
    let servers = read(&w.root.join("config/mcp-lazy/servers.json"));
    assert_eq!(servers["local"]["env"]["TOKEN"], "${MY_TOKEN}", "Gemini's $VAR became ${{VAR}}");

    let opencode = w.root.join("opencode.json");
    fs::write(
        &opencode,
        json!({"mcp": {"oc": {"type": "local", "command": [FAKE, "--tools", "o"], "environment": {"A": "1"}, "enabled": true}}})
            .to_string(),
    )
    .unwrap();
    let out =
        w.command_with(&["import", "opencode", "--write", "--file", opencode.to_str().unwrap()]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        read(&opencode)["mcp"]["oc"],
        json!({"type": "local", "command": [LAZY, "connect", "oc"], "enabled": true})
    );
    let servers = read(&w.root.join("config/mcp-lazy/servers.json"));
    assert_eq!(servers["oc"], json!({"command": FAKE, "args": ["--tools", "o"], "env": {"A": "1"}}));

    // The imported entry works through mcp-lazy.
    let mut c = w.client("oc");
    c.init();
    assert_eq!(c.tool_names(2), ["o"]);
    c.close();
}

#[test]
fn import_from_editors() {
    let w = World::new("editors");
    w.servers(json!({}));
    // Cursor, Windsurf and Antigravity share Claude Code's `mcpServers` format.
    let cursor = w.root.join("cursor-mcp.json");
    fs::write(
        &cursor,
        json!({"mcpServers": {
            "cu": {"command": FAKE, "args": ["--tools", "c"], "env": {"T": "${env:MY_TOKEN}"}},
            "ws": {"command": FAKE, "args": ["${workspaceFolder}"]},
            "remote": {"url": "https://example.com/mcp"}
        }})
        .to_string(),
    )
    .unwrap();
    let out = w.command_with(&["import", "cursor", "--write", "--file", cursor.to_str().unwrap()]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && text.contains("move  cu") && text.contains("skip  ws"), "{text}");
    let doc = read(&cursor);
    assert_eq!(doc["mcpServers"]["cu"], json!({"command": LAZY, "args": ["connect", "cu"]}));
    assert_eq!(doc["mcpServers"]["ws"]["args"], json!(["${workspaceFolder}"]), "left alone");
    assert_eq!(read(&w.root.join("config/mcp-lazy/servers.json"))["cu"]["env"]["T"], "${MY_TOKEN}");

    // VS Code: `servers`, with `type`.
    let vscode = w.root.join("vscode-mcp.json");
    fs::write(
        &vscode,
        json!({"servers": {"vs": {"type": "stdio", "command": FAKE, "args": ["--tools", "v"]}}, "inputs": []})
            .to_string(),
    )
    .unwrap();
    let out = w.command_with(&["import", "vscode", "--write", "--file", vscode.to_str().unwrap()]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let doc = read(&vscode);
    assert_eq!(doc["servers"]["vs"], json!({"type": "stdio", "command": LAZY, "args": ["connect", "vs"]}));
    assert_eq!(doc["inputs"], json!([]));
    let mut c = w.client("vs");
    c.init();
    assert_eq!(c.tool_names(2), ["v"]);
    c.close();

    // A file with comments is refused with a hint, and left as it was.
    let commented = "{\n  // mine\n  \"servers\": {}\n}\n";
    fs::write(&vscode, commented).unwrap();
    let out = w.command_with(&["import", "vscode", "--file", vscode.to_str().unwrap()]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("comments"), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(fs::read_to_string(&vscode).unwrap(), commented);
}

#[test]
fn import_with_a_hub_entry_removes_the_servers_it_serves() {
    let w = World::new("hubimport");
    w.servers(json!({"old": {"command": FAKE, "args": ["--tools", "o"]}}));
    let claude = w.root.join("claude-hub.json");
    let write = |doc: Value| fs::write(&claude, doc.to_string()).unwrap();
    write(json!({
        "numStartups": 3,
        "mcpServers": {
            "hub": {"type": "stdio", "command": LAZY, "args": ["hub", "--except", "kept"], "env": {}},
            "ms365": {"type": "stdio", "command": FAKE, "args": ["--tools", "m"], "env": {}},
            "old": {"type": "stdio", "command": FAKE, "args": ["--tools", "o"], "env": {}},
            "kept": {"type": "stdio", "command": FAKE, "args": ["--tools", "k"], "env": {}}
        }
    }));
    let import = |write: bool| {
        let mut args = vec!["import", "claude", "--file", claude.to_str().unwrap()];
        if write {
            args.push("--write");
        }
        let out = w.command_with(&args).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    let text = import(false);
    assert!(text.contains(&format!("move  ms365: {FAKE} (served by hub)")), "{text}");
    assert!(text.contains("link  old: already in servers.json (served by hub)"), "{text}");
    assert!(text.contains("move  kept: ") && !text.contains(&format!("kept: {FAKE} (served")), "{text}");
    assert!(text.contains("skip  hub: already uses mcp-lazy"), "{text}");
    assert!(read(&claude)["mcpServers"]["ms365"]["command"] == FAKE, "a dry run changes nothing");

    import(true);
    let doc = read(&claude);
    let names: Vec<&String> = doc["mcpServers"].as_object().unwrap().keys().collect();
    assert_eq!(names, ["hub", "kept"], "served servers are gone, not `connect` entries: {doc}");
    assert_eq!(doc["mcpServers"]["kept"]["args"], json!(["connect", "kept"]), "the hub excludes it");
    assert_eq!(doc["numStartups"], 3);
    let servers = read(&w.root.join("config/mcp-lazy/servers.json"));
    assert_eq!(servers["ms365"]["args"], json!(["--tools", "m"]));
    assert_eq!(servers["kept"]["args"], json!(["--tools", "k"]));

    // opencode: the hub is the first word of `command`.
    let opencode = w.root.join("opencode-hub.json");
    fs::write(
        &opencode,
        json!({"mcp": {
            "hub": {"type": "local", "command": [LAZY, "hub"], "enabled": true},
            "oc": {"type": "local", "command": [FAKE, "--tools", "x"], "enabled": true}
        }})
        .to_string(),
    )
    .unwrap();
    let out =
        w.command_with(&["import", "opencode", "--write", "--file", opencode.to_str().unwrap()]).output().unwrap();
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("(served by hub)"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let doc = read(&opencode);
    assert!(doc["mcp"].get("oc").is_none() && doc["mcp"].get("hub").is_some(), "{doc}");
}

#[test]
fn auto_import_moves_a_server_added_while_the_daemon_runs() {
    let w = World::new("autoimport");
    w.servers(json!({"fake": w.fake(json!({}))}));
    let claude = w.root.join(".claude.json");
    fs::write(&claude, json!({"numStartups": 3, "mcpServers": {}}).to_string()).unwrap();
    let out = w.command_with(&["auto-import", "claude"]).stdin(Stdio::null()).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    // A session keeps the daemon up; then a new server is added to Claude Code.
    let mut c = w.client("fake");
    c.init();
    let mut doc = read(&claude);
    doc["mcpServers"]["late"] = json!({"type": "stdio", "command": FAKE, "args": ["--tools", "l"], "env": {}});
    fs::write(&claude, doc.to_string()).unwrap();

    let moved = wait_until(Duration::from_secs(10), || read(&claude)["mcpServers"]["late"]["command"] == LAZY);
    assert!(moved, "not imported: {}\n{}", read(&claude), w.log());
    assert_eq!(read(&claude)["numStartups"], 3, "the rest of the file is untouched");
    assert_eq!(read(&w.root.join("config/mcp-lazy/servers.json"))["late"]["args"], json!(["--tools", "l"]));
    // Logged after the file is rewritten.
    let logged = || w.log().contains("auto-import: claude: moved late");
    assert!(wait_until(Duration::from_secs(5), logged), "{}", w.log());
    assert!(w.root.join(".claude.json.bak-mcp-lazy-auto").exists());
    c.close();
}

// ---------------------------------------------------------------------------
// shared servers

fn pid_of(text: &str) -> u32 {
    text.strip_prefix("pid=")
        .and_then(|t| t.split(' ').next())
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("{text}"))
}

#[test]
fn a_shared_server_runs_once_for_all_sessions_and_stops_when_the_last_leaves() {
    let w = World::new("shared");
    w.servers(json!({"api": w.fake(json!({"shared": true}))}));
    let mut a = w.client("api");
    a.init();
    let mut b = w.client("api");
    b.init();
    assert_eq!(w.starts(), 1, "only the probe ran");

    // Both sessions use id 2: each gets its own answer, from the same process.
    let ta = a.call_text(2, "echo");
    let tb = b.call_text(2, "echo");
    assert_eq!(ta, tb, "one process answered both");
    assert_eq!(w.starts(), 2, "the probe and one shared server");
    let pid = pid_of(&ta);

    // The same id in flight in two sessions at once.
    a.send(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "sleep", "arguments": {"ms": 300}}}));
    let rb = b.request(3, "tools/call", json!({"name": "echo", "arguments": {}}));
    let ra = a.answer(3, "tools/call");
    assert!(ra["result"]["content"][0]["text"].as_str().unwrap().ends_with("tool=sleep"), "{ra}");
    assert!(rb["result"]["content"][0]["text"].as_str().unwrap().ends_with("tool=echo"), "{rb}");

    let out = w.command_with(&["status", "--json"]).stdin(Stdio::null()).output().unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let sessions = v["sessions"].as_array().unwrap();
    assert!(sessions.iter().all(|s| s["pid"] == pid && s["shared_by"] == 2 && s["shared"] == true), "{v}");
    let table = w.command_with(&["status"]).stdin(Stdio::null()).output().unwrap();
    let text = String::from_utf8_lossy(&table.stdout);
    assert!(text.contains("shared"), "{text}");

    // Stopping it from one session would cut the other off.
    let (text, err) = call_lifetime(&mut a, 4, json!({"action": "stop"}));
    assert!(err && text.contains("shared with 1 other session"), "{text}");

    // One session leaving does not stop it.
    b.close();
    assert_eq!(pid_of(&a.call_text(5, "echo")), pid);
    assert_eq!(w.starts(), 2);
    assert!(alive(pid));

    // The last one does.
    a.close();
    assert!(wait_until(Duration::from_secs(8), || !alive(pid)), "the shared server should stop");
}

#[test]
fn a_shared_server_asks_and_notifies_the_session_that_called() {
    let w = World::new("shared-ask");
    w.servers(json!({"api": w.fake(json!({"shared": true}))}));
    let mut a = w.client("api");
    a.init_with(json!({"sampling": {}}));
    let mut b = w.client("api");
    b.init_with(json!({"sampling": {}, "roots": {}}));
    b.call_text(2, "echo");

    // Sampling goes to the session whose call asked for it, even though b called last before.
    a.send(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "ask", "arguments": {}}}));
    let ask = a.next_with("sampling/createMessage", Duration::from_secs(10)).expect("a is asked");
    a.send(json!({"jsonrpc": "2.0", "id": ask["id"], "result": {"model": "model-a", "role": "assistant",
        "content": {"type": "text", "text": "hi"}}}));
    let r = a.answer(3, "tools/call");
    assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("model-a"), "{r}");
    assert!(b.next_with("sampling/createMessage", Duration::from_millis(300)).is_none(), "b was not asked");

    // Only b supports roots: a's call is answered with b's roots.
    a.send(json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call",
        "params": {"name": "ask", "arguments": {"method": "roots/list"}}}));
    let ask = b.next_with("roots/list", Duration::from_secs(10)).expect("b is asked");
    b.send(json!({"jsonrpc": "2.0", "id": ask["id"], "result": {"roots": [{"uri": "file:///b"}]}}));
    let r = a.answer(4, "tools/call");
    assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("file:///b"), "{r}");

    // Progress goes to the caller, with its own token.
    let r = a.request(5, "tools/call", json!({"name": "progress", "arguments": {}, "_meta": {"progressToken": "tok"}}));
    assert!(r.get("result").is_some(), "{r}");
    let p = a.next_with("notifications/progress", Duration::from_secs(5)).expect("progress for a");
    assert_eq!(p["params"]["progressToken"], "tok");
    assert!(b.next_with("notifications/progress", Duration::from_millis(300)).is_none());
    assert_eq!(w.starts(), 2);
    a.close();
    b.close();
}

#[test]
fn the_hub_and_connect_share_one_process() {
    let w = World::new("shared-hub");
    w.servers(json!({"api": w.fake(json!({"shared": true})), "own": w.named("own", "x", false)}));
    let mut h = w.hub(&[]);
    h.init();
    let mut c = w.client("api");
    c.init();
    let from_hub = h.call_text(2, "api__echo");
    let direct = c.call_text(2, "echo");
    assert_eq!(pid_of(&from_hub), pid_of(&direct));
    assert_eq!(w.starts(), 2, "the probe and one shared server");
    let out = w.command_with(&["status", "--json"]).stdin(Stdio::null()).output().unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let hub = v["sessions"].as_array().unwrap().iter().find(|s| s["kind"] == "hub").unwrap().clone();
    let api = hub["servers"].as_array().unwrap().iter().find(|s| s["name"] == "api").unwrap().clone();
    assert_eq!(api["shared_by"], 2, "{v}");
    h.close();
    assert_eq!(pid_of(&c.call_text(3, "echo")), pid_of(&direct), "still up for the other session");
    c.close();
}

// A real start that never answers `initialize`: `--hang-init FILE` of the fake
// server, with MCP_LAZY_START_TIMEOUT short (the timeout) or long (the client leaving).

fn call(id: u64, tool: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": tool, "arguments": {}}})
}

/// The pids a fake server wrote to `file` (the last word of each line).
fn pids_in(file: &Path) -> Vec<u32> {
    let text = fs::read_to_string(file).unwrap_or_default();
    text.lines().filter_map(|l| l.split_whitespace().last()?.parse().ok()).collect()
}

/// The sessions `mcp-lazy status` lists; none when the daemon is not running.
fn sessions(w: &World) -> Vec<Value> {
    let out = w.command_with(&["status", "--json"]).stdin(Stdio::null()).output().unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    v["sessions"].as_array().cloned().unwrap_or_default()
}

/// Close a client's stdin without waiting for its process: `Client::close`
/// would wait for ever on a session the daemon does not end.
fn hang_up(c: Client) -> Child {
    let Client { child, stdin, .. } = c;
    drop(stdin);
    child
}

/// Whether a client process ends by itself.
fn exits(mut child: Child) -> bool {
    let ended = wait_until(Duration::from_secs(10), || matches!(child.try_wait(), Ok(Some(_))));
    if !ended {
        let _ = child.kill();
        let _ = child.wait();
    }
    ended
}

/// Whether the daemon idles out (MCP_LAZY_DAEMON_IDLE is one second in tests).
fn daemon_exits(w: &World) -> bool {
    wait_until(Duration::from_secs(10), || w.endpoint().is_none())
}

fn timed_out(r: &Value, secs: u64) -> bool {
    r["error"]["message"].as_str().is_some_and(|m| m.contains(&format!("did not answer `initialize` within {secs}s")))
}

#[test]
fn a_start_that_never_answers_times_out_and_the_next_call_starts_again() {
    let mut w = World::new("start-tout");
    w.set_env("MCP_LAZY_START_TIMEOUT", "2");
    let (hang, children) = (w.root.join("hang"), w.root.join("children"));
    // Like `npx` -> `node`: the kill has to reach what the server started too.
    w.servers(json!({"fake": w.fake(json!({"args": ["--child", children, "--hang-init", hang]}))}));
    let mut c = w.client("fake");
    c.init();
    assert_eq!(w.starts(), 1, "only the probe ran");

    fs::write(&hang, "").unwrap();
    let asked = Instant::now();
    c.send(call(2, "echo"));
    // Meanwhile the session answers what needs no server.
    let pong = c.request(3, "ping", json!({}));
    assert!(pong.get("result").is_some(), "{pong}");
    assert!(!c.notes.iter().any(|m| m["id"] == 2), "the ping was answered during the start");
    let r = c.answer(2, "tools/call");
    assert!(timed_out(&r, 2), "{r}");
    assert!(asked.elapsed() >= Duration::from_secs(2), "{:?}", asked.elapsed());

    let mut pids = pids_in(&w.marker);
    assert_eq!(pids.len(), 2, "the probe and the start that hung");
    pids.remove(0);
    pids.push(pids_in(&children)[1]);
    let gone = wait_until(Duration::from_secs(5), || pids.iter().all(|p| !alive(*p)));
    assert!(gone, "still running after the timeout: {pids:?}\n{}", w.log());
    let s = sessions(&w);
    assert!(s.len() == 1 && s[0]["state"] == "sleeping", "{s:?}");

    // Once the cause is gone the next call starts it again.
    fs::remove_file(&hang).unwrap();
    assert!(c.call_text(4, "echo").ends_with("tool=echo"));
    assert_eq!(w.starts(), 3);
    c.close();
}

#[test]
fn calls_made_while_the_server_starts_wait_for_it() {
    let mut w = World::new("start-queue");
    w.set_env("MCP_LAZY_START_TIMEOUT", "120");
    let hang = w.root.join("hang");
    w.servers(json!({"fake": w.fake(json!({"args": ["--hang-init", hang]}))}));
    let mut c = w.client("fake");
    c.init();
    fs::write(&hang, "").unwrap();
    c.send(call(2, "echo"));
    assert!(wait_until(Duration::from_secs(10), || w.starts() == 2), "{}", w.log());
    c.send(call(3, "sleep"));
    let pong = c.request(4, "ping", json!({}));
    assert!(pong.get("result").is_some(), "{pong}");
    assert!(!c.notes.iter().any(|m| m["id"] == 2 || m["id"] == 3), "nothing is answered before the server is up");

    // The server answers at last: both calls reach it, the first one first.
    fs::remove_file(&hang).unwrap();
    let first = c.answer(2, "tools/call");
    assert!(!c.notes.iter().any(|m| m["id"] == 3), "answered in the order asked");
    let second = c.answer(3, "tools/call");
    let text = |r: &Value| r["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{r}")).to_string();
    assert!(text(&first).ends_with("tool=echo") && text(&second).ends_with("tool=sleep"));
    assert_eq!(pid_of(&text(&first)), pid_of(&text(&second)), "one server for both");
    assert_eq!(w.starts(), 2, "the probe and one start");
    c.close();
}

#[test]
fn closing_the_client_cancels_a_start_that_never_answers() {
    let mut w = World::new("start-cancel");
    // Long enough that only the client leaving explains the server's end.
    w.set_env("MCP_LAZY_START_TIMEOUT", "120");
    let (hang, children) = (w.root.join("hang"), w.root.join("children"));
    w.servers(json!({"fake": w.fake(json!({"args": ["--child", children, "--hang-init", hang]}))}));
    let mut c = w.client("fake");
    c.init();
    fs::write(&hang, "").unwrap();
    c.send(call(2, "echo"));
    let started =
        wait_until(Duration::from_secs(10), || pids_in(&w.marker).len() == 2 && pids_in(&children).len() == 2);
    assert!(started, "{}", w.log());
    let pids = [pids_in(&w.marker)[1], pids_in(&children)[1]];
    assert!(alive(pids[0]), "the server is starting");
    let s = sessions(&w);
    assert!(s.len() == 1 && s[0]["state"] == "starting", "{s:?}");

    let client = hang_up(c);
    let gone = wait_until(Duration::from_secs(10), || pids.iter().all(|p| !alive(*p)));
    assert!(gone, "still running after the client left: {pids:?}\n{}", w.log());
    assert!(exits(client), "connect should end with its session");
    assert!(sessions(&w).is_empty(), "the session is gone");
    assert!(daemon_exits(&w), "the daemon should idle out\n{}", w.log());
}

#[test]
fn a_shared_start_that_never_answers_fails_every_waiting_session() {
    let mut w = World::new("sh-start-to");
    w.set_env("MCP_LAZY_START_TIMEOUT", "2");
    let hang = w.root.join("hang");
    w.servers(json!({"api": w.fake(json!({"shared": true, "args": ["--hang-init", hang]}))}));
    let mut a = w.client("api");
    a.init();
    let mut b = w.client("api");
    b.init();
    fs::write(&hang, "").unwrap();
    a.send(call(2, "echo"));
    b.send(call(2, "echo"));
    for c in [&mut a, &mut b] {
        let r = c.answer(2, "tools/call");
        assert!(timed_out(&r, 2), "{r}");
    }
    let pids = pids_in(&w.marker);
    assert_eq!(pids.len(), 2, "the probe and one start for both sessions");
    assert!(wait_until(Duration::from_secs(5), || !alive(pids[1])), "the server that hung should be gone");
    let s = sessions(&w);
    assert!(s.len() == 2 && s.iter().all(|s| s["state"] == "sleeping"), "{s:?}");

    fs::remove_file(&hang).unwrap();
    let (ta, tb) = (a.call_text(3, "echo"), b.call_text(3, "echo"));
    assert_eq!(pid_of(&ta), pid_of(&tb), "one process answered both");
    assert_eq!(w.starts(), 3);
    a.close();
    b.close();
}

#[test]
fn a_shared_start_is_cancelled_when_its_last_session_leaves() {
    let mut w = World::new("sh-start-can");
    w.set_env("MCP_LAZY_START_TIMEOUT", "120");
    let hang = w.root.join("hang");
    w.servers(json!({"api": w.fake(json!({"shared": true, "args": ["--hang-init", hang]}))}));
    let mut a = w.client("api");
    a.init();
    let mut b = w.client("api");
    b.init();
    fs::write(&hang, "").unwrap();
    a.send(call(2, "echo"));
    b.send(call(2, "echo"));
    let waiting = |n: usize| {
        let s = sessions(&w);
        s.len() == n && s.iter().all(|s| s["state"] == "starting" && s["shared_by"] == n)
    };
    // Both wait for the one start, whose process is up.
    let started = wait_until(Duration::from_secs(10), || waiting(2) && w.starts() == 2);
    assert!(started, "{:?}\n{}", sessions(&w), w.log());
    let pids = pids_in(&w.marker);

    // One session leaving does not end a start the other still waits for.
    let a = hang_up(a);
    assert!(wait_until(Duration::from_secs(10), || waiting(1)), "{:?}", sessions(&w));
    assert!(alive(pids[1]), "still starting for the other session");
    assert!(exits(a));

    // The last one does.
    let b = hang_up(b);
    assert!(wait_until(Duration::from_secs(10), || !alive(pids[1])), "{}", w.log());
    assert!(exits(b));
    assert_eq!(w.starts(), 2);
    assert!(daemon_exits(&w), "the daemon should idle out\n{}", w.log());
}

/// The hub's server `name`, which does not answer `initialize` while `hang` exists.
fn hanging(w: &World, name: &str, hang: &Path) -> Value {
    let mut s = w.named(name, "x", false);
    s["args"].as_array_mut().unwrap().extend([json!("--hang-init"), json!(hang)]);
    s
}

#[test]
fn the_hub_times_out_a_start_that_never_answers() {
    let mut w = World::new("hub-start-to");
    w.set_env("MCP_LAZY_START_TIMEOUT", "2");
    let hang = w.root.join("hang");
    w.servers(json!({"one": hanging(&w, "one", &hang), "two": w.named("two", "y", false)}));
    let mut h = w.hub(&[]);
    h.init();
    fs::write(&hang, "").unwrap();
    h.send(call(2, "one__x"));
    // The hub's other servers are not held up.
    assert!(h.call_text(3, "two__y").ends_with("server=two tool=y"));
    let r = h.answer(2, "tools/call");
    assert!(timed_out(&r, 2), "{r}");
    let pids = pids_in(&w.root.join("starts-one"));
    assert_eq!(pids.len(), 2, "the probe and the start that hung");
    assert!(wait_until(Duration::from_secs(5), || !alive(pids[1])), "the server that hung should be gone");

    fs::remove_file(&hang).unwrap();
    assert!(h.call_text(4, "one__x").ends_with("server=one tool=x"));
    assert_eq!(w.starts_of("one"), 3);
    h.close();
}

#[test]
fn closing_the_hub_client_cancels_a_start_that_never_answers() {
    let mut w = World::new("hub-start-ca");
    w.set_env("MCP_LAZY_START_TIMEOUT", "120");
    let hang = w.root.join("hang");
    w.servers(json!({"one": hanging(&w, "one", &hang)}));
    let mut h = w.hub(&[]);
    h.init();
    fs::write(&hang, "").unwrap();
    h.send(call(2, "one__x"));
    assert!(wait_until(Duration::from_secs(10), || w.starts_of("one") == 2), "{}", w.log());
    let pid = pids_in(&w.root.join("starts-one"))[1];
    assert!(alive(pid), "the server is starting");

    let client = hang_up(h);
    assert!(wait_until(Duration::from_secs(10), || !alive(pid)), "{}", w.log());
    assert!(exits(client), "the hub should end with its session");
    assert!(sessions(&w).is_empty(), "the session is gone");
    assert!(daemon_exits(&w), "the daemon should idle out\n{}", w.log());
}

/// A session on a raw connection that calls `tool` (so it is attached to its
/// shared server) and from then on does not read what it is sent.
fn silent_session(w: &World, header: &str, tool: &str) -> BufReader<Box<dyn ReadWrite>> {
    let mut s = BufReader::new(w.raw());
    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": init_params()});
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": tool, "arguments": {}}});
    write!(s.get_mut(), "{header}\n{init}\n{call}\n").unwrap();
    loop {
        let mut line = String::new();
        assert!(s.read_line(&mut line).unwrap() > 0, "the connection closed before the call was answered");
        let v: Value = serde_json::from_str(&line).unwrap();
        if v["id"] == 2 {
            assert!(v.get("result").is_some(), "{v}");
            return s;
        }
    }
}

/// `tools/call burst`: `count` log notifications of 64 KiB for every session, then the answer.
fn burst(c: &mut Client, id: u64, count: u64) {
    let r = c.request(id, "tools/call", json!({"name": "burst", "arguments": {"count": count, "bytes": 65536}}));
    assert!(r.get("result").is_some(), "{r}");
    let got: Vec<u64> = c
        .notes
        .iter()
        .filter(|n| n["method"] == "notifications/message")
        .filter_map(|n| n["params"]["data"]["n"].as_u64())
        .collect();
    assert_eq!(got, (0..count).collect::<Vec<_>>(), "every notification, in order");
    c.notes.clear();
}

/// One session of a shared server stops reading while 8 MiB are sent to every
/// session: far more than its connection takes. The other is served all the same.
fn a_silent_session_holds_up_nobody(test: &str, header: &str, tool: &str) {
    let w = World::new(test);
    w.servers(json!({"api": w.fake(json!({"shared": true}))}));
    let mut a = w.client("api");
    a.init();
    let pid = pid_of(&a.call_text(2, "echo"));
    let mut b = silent_session(&w, header, tool);

    burst(&mut a, 3, 128);
    assert_eq!(pid_of(&a.call_text(4, "echo")), pid);
    assert_eq!(w.starts(), 2, "the probe and one shared server");
    assert_eq!(sessions(&w).len(), 2, "the silent session is behind, not gone");

    // Once it reads again it gets everything, in order.
    let mut got = Vec::new();
    while got.len() < 128 {
        let mut line = String::new();
        assert!(b.read_line(&mut line).unwrap() > 0, "closed after {} notifications", got.len());
        let v: Value = serde_json::from_str(&line).unwrap();
        if v["method"] == "notifications/message" {
            got.push(v.pointer("/params/data/n").and_then(Value::as_u64).unwrap());
        }
    }
    assert_eq!(got, (0..128).collect::<Vec<_>>());
    a.close();
}

#[test]
fn a_session_that_stops_reading_does_not_stall_a_shared_server() {
    a_silent_session_holds_up_nobody("shared-silent", "api", "echo");
}

#[test]
fn a_hub_that_stops_reading_does_not_stall_a_shared_server() {
    a_silent_session_holds_up_nobody("silent-hub", "@hub", "api__echo");
}

#[test]
fn a_session_too_far_behind_a_shared_server_is_disconnected() {
    let mut w = World::new("sh-overflow");
    w.set_env("MCP_LAZY_SHARED_QUEUE_MB", "1");
    w.servers(json!({"api": w.fake(json!({"shared": true}))}));
    let mut a = w.client("api");
    a.init();
    let pid = pid_of(&a.call_text(2, "echo"));
    let mut b = silent_session(&w, "api", "echo");

    // 16 MiB of progress for the silent session alone: far over its limit of 1 MiB.
    let flood = |id: u64| {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "burst",
            "arguments": {"count": 256, "bytes": 65536}, "_meta": {"progressToken": format!("t{id}")}}})
    };
    let mut last = 11;
    writeln!(b.get_mut(), "{}", flood(last)).unwrap();
    assert_eq!(pid_of(&a.call_text(3, "echo")), pid, "answered after the flood, by the same process");
    // Only what the system does not buffer for the connection waits in the queue, and
    // how much that is depends on the system: flood again until the queue is over its limit.
    let disconnected = || w.log().contains("disconnected a session that does not read");
    while !wait_until(Duration::from_secs(3), disconnected) && last < 26 {
        last += 1;
        // Fails once the daemon has closed the connection.
        let _ = writeln!(b.get_mut(), "{}", flood(last));
    }
    assert!(disconnected(), "{}", w.log());
    let gone = wait_until(Duration::from_secs(10), || sessions(&w).len() == 1);
    assert!(gone, "the silent session is gone: {:?}\n{}", sessions(&w), w.log());
    assert_eq!(sessions(&w)[0]["shared_by"], 1);
    assert_eq!(pid_of(&a.call_text(4, "echo")), pid, "the shared server stayed up for the other session");

    // Its connection was closed: reading it ends instead of waiting for more.
    let mut rest = Vec::new();
    let _ = b.read_to_end(&mut rest);
    let answered = String::from_utf8_lossy(&rest).contains(&format!("\"id\":{last}"));
    assert!(!answered, "its last call was dropped, not answered");
    a.close();
}

/// What a shared fake server was asked about subscriptions, as `<method> <uri>`, by process.
fn subscription_log(w: &World, pid: u32) -> Vec<String> {
    let text = fs::read_to_string(w.root.join("subs")).unwrap_or_default();
    text.lines().filter_map(|l| l.strip_prefix(&format!("{pid} resources/"))).map(String::from).collect()
}

fn shared_with_resources(test: &str) -> World {
    let w = World::new(test);
    let mut api = w.fake(json!({"shared": true, "args": ["--extras"]}));
    api["env"]["FAKE_MCP_LOG"] = json!(w.root.join("subs"));
    w.servers(json!({"api": api}));
    w
}

fn stop_shared(w: &World, pid: u32) {
    let out = w.command_with(&["stop", "api"]).stdin(Stdio::null()).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("stopped"), "{}", String::from_utf8_lossy(&out.stdout));
    assert!(wait_until(Duration::from_secs(8), || !alive(pid)), "the shared server should stop");
}

const UPDATED: &str = "notifications/resources/updated";
const DOC: &str = "fake://fake/doc";

#[test]
fn subscriptions_survive_a_restart_of_a_shared_server() {
    let w = shared_with_resources("shared-resub");
    let mut a = w.client("api");
    a.init();
    let mut b = w.client("api");
    b.init();
    let r = a.request(2, "resources/subscribe", json!({"uri": DOC}));
    assert_eq!(r["result"], json!({}), "{r}");
    let first = pid_of(&a.call_text(3, "touch"));
    assert_eq!(a.next_with(UPDATED, Duration::from_secs(5)).expect("a is subscribed")["params"]["uri"], DOC);
    assert_eq!(subscription_log(&w, first), ["subscribe fake://fake/doc"]);

    // Only a is attached so far, so it may stop the process. Another session's call starts a new one.
    stop_shared(&w, first);
    let second = pid_of(&b.call_text(2, "touch"));
    assert_ne!(first, second);
    assert_eq!(subscription_log(&w, second), ["subscribe fake://fake/doc"], "repeated to the new process");
    assert!(a.next_with(UPDATED, Duration::from_secs(5)).is_some(), "a is still subscribed after the restart");
    assert!(b.next_with(UPDATED, Duration::from_millis(300)).is_none(), "b never subscribed");
    assert!(a.notes.iter().all(|n| n.get("id").is_none()), "no answer to a request a did not make: {:?}", a.notes);

    // A second subscriber after the restart: the process is not asked again, and both hear of changes.
    let r = b.request(3, "resources/subscribe", json!({"uri": DOC}));
    assert_eq!(r["result"], json!({}), "{r}");
    b.call_text(4, "touch");
    assert!(a.next_with(UPDATED, Duration::from_secs(5)).is_some());
    assert!(b.next_with(UPDATED, Duration::from_secs(5)).is_some());
    assert_eq!(subscription_log(&w, second).len(), 1);

    // The server hears only the last unsubscribe.
    let r = a.request(4, "resources/unsubscribe", json!({"uri": DOC}));
    assert_eq!(r["result"], json!({}), "{r}");
    a.call_text(5, "touch");
    assert!(b.next_with(UPDATED, Duration::from_secs(5)).is_some(), "b is still subscribed");
    assert!(a.next_with(UPDATED, Duration::from_millis(300)).is_none());
    assert_eq!(subscription_log(&w, second).len(), 1);
    let r = b.request(5, "resources/unsubscribe", json!({"uri": DOC}));
    assert_eq!(r["result"], json!({}), "{r}");
    assert_eq!(subscription_log(&w, second), ["subscribe fake://fake/doc", "unsubscribe fake://fake/doc"]);
    assert_eq!(w.starts(), 3, "the probe and two shared servers");
    a.close();
    b.close();
}

#[test]
fn a_subscribe_that_restarts_a_shared_server_is_sent_once() {
    let w = shared_with_resources("resub-once");
    let mut a = w.client("api");
    a.init();
    let mut b = w.client("api");
    b.init();
    a.request(2, "resources/subscribe", json!({"uri": DOC}));
    let first = pid_of(&a.call_text(3, "echo"));
    stop_shared(&w, first);

    // b's own subscribe starts the new process: that request is all the process needs to hear.
    let r = b.request(2, "resources/subscribe", json!({"uri": DOC}));
    assert_eq!(r["result"], json!({}), "{r}");
    let second = pid_of(&b.call_text(3, "touch"));
    assert_ne!(first, second);
    assert_eq!(subscription_log(&w, second), ["subscribe fake://fake/doc"]);
    assert!(a.next_with(UPDATED, Duration::from_secs(5)).is_some(), "a is still subscribed after the restart");
    assert!(b.next_with(UPDATED, Duration::from_secs(5)).is_some());

    // While others stay subscribed, an unsubscribe is not for the server, running or not.
    let r = a.request(4, "tools/call", json!({"name": "exit", "arguments": {}}));
    assert!(r.get("error").is_some(), "{r}");
    assert!(wait_until(Duration::from_secs(8), || !alive(second)));
    let r = a.request(5, "resources/unsubscribe", json!({"uri": DOC}));
    assert_eq!(r["result"], json!({}), "{r}");
    assert_eq!(w.starts(), 3, "it did not start a process");
    let third = pid_of(&a.call_text(6, "touch"));
    assert_eq!(subscription_log(&w, third), ["subscribe fake://fake/doc"]);
    assert!(b.next_with(UPDATED, Duration::from_secs(5)).is_some(), "b is still subscribed");
    assert!(a.next_with(UPDATED, Duration::from_millis(300)).is_none());
    a.close();
    b.close();
}

// ---- working directory -------------------------------------------------------

/// Whether a directory a server reported is `want` (symlinks and Windows prefixes aside).
fn same_dir(reported: &str, want: &Path) -> bool {
    match (fs::canonicalize(reported), fs::canonicalize(want)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Servers with a `cwd` tool: `here` (no `cwd`), `fixed` (its own `cwd`) and
/// `everyone` (shared, no `cwd`). Returns two project directories and `fixed`'s.
fn cwd_world(test: &str) -> (World, PathBuf, PathBuf, PathBuf) {
    let w = World::new(test);
    let (a, b, fixed) = (w.root.join("projA"), w.root.join("projB"), w.root.join("fixed"));
    for d in [&a, &b, &fixed] {
        fs::create_dir_all(d).unwrap();
    }
    let mut pinned = w.named("fixed", "cwd", false);
    pinned["cwd"] = json!(fixed);
    let mut shared = w.named("everyone", "cwd", false);
    shared["shared"] = json!(true);
    w.servers(json!({"here": w.named("here", "cwd", false), "fixed": pinned, "everyone": shared}));
    (w, a, b, fixed)
}

/// `mcp-lazy ARGS` started in `dir`, like a client opened in that project.
fn spawn_in(w: &World, dir: &Path, args: &[&str]) -> Client {
    let mut cmd = w.command_with(args);
    cmd.current_dir(dir);
    w.spawn(cmd)
}

#[test]
fn a_server_without_cwd_runs_where_its_session_was_opened() {
    let (w, a, b, fixed) = cwd_world("cwd");
    // The first session, from projA, starts the daemon.
    let mut first = spawn_in(&w, &a, &["connect", "here"]);
    first.init();
    let got = first.call_text(2, "cwd");
    assert!(same_dir(&got, &a), "{got}");
    // One opened later from projB gets its server in projB, not where the daemon started.
    let mut second = spawn_in(&w, &b, &["connect", "here"]);
    second.init();
    let got = second.call_text(2, "cwd");
    assert!(same_dir(&got, &b), "{got}");
    assert_eq!(w.starts_of("here"), 3, "one probe for both directories, then a server each");

    // An explicit `cwd` wins; a shared server runs in the home directory.
    let mut pinned = spawn_in(&w, &b, &["connect", "fixed"]);
    pinned.init();
    let got = pinned.call_text(2, "cwd");
    assert!(same_dir(&got, &fixed), "{got}");
    let mut shared = spawn_in(&w, &b, &["connect", "everyone"]);
    shared.init();
    let got = shared.call_text(2, "cwd");
    assert!(same_dir(&got, &w.root), "{got}");

    // A connector that sends only the name (an older one) is still served, in
    // the daemon's own directory: home, not projA where it was started.
    let mut old = w.raw();
    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": init_params()});
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "cwd", "arguments": {}}});
    write!(old, "here\n{init}\n{call}\n").unwrap();
    let answer = BufReader::new(old)
        .lines()
        .map_while(Result::ok)
        .filter_map(|l| serde_json::from_str::<Value>(&l).ok())
        .find(|m| m["id"] == 2)
        .expect("an answer");
    let got = answer["result"]["content"][0]["text"].as_str().unwrap_or_default();
    assert!(same_dir(got, &w.root), "{answer}");
    assert_eq!(w.log().matches("listening on").count(), 1, "one daemon served them all\n{}", w.log());
    for c in [first, second, pinned, shared] {
        c.close();
    }
}

#[test]
fn the_hub_runs_servers_without_cwd_where_it_was_opened() {
    let (w, a, b, fixed) = cwd_world("hubcwd");
    // Another session starts the daemon from projA and probes `here`.
    let mut first = spawn_in(&w, &a, &["connect", "here"]);
    first.init();
    let mut h = spawn_in(&w, &b, &["hub"]);
    h.init();
    let got = h.call_text(2, "here__cwd");
    assert!(same_dir(&got, &b), "{got}");
    assert_eq!(w.starts_of("here"), 2, "the probe made for projA served the hub too");
    let got = h.call_text(3, "fixed__cwd");
    assert!(same_dir(&got, &fixed), "{got}");
    let got = h.call_text(4, "everyone__cwd");
    assert!(same_dir(&got, &w.root), "{got}");
    h.close();
    first.close();
}

// ---- one daemon per servers.json ---------------------------------------------

#[test]
fn each_servers_json_has_a_daemon_of_its_own() {
    let w = World::new("twoconfig");
    let (a, b) = (w.root.join("a.json"), w.root.join("b.json"));
    let one = json!({"one": w.named("one", "x", false), "same": w.named("fromA", "a", false)});
    let two = json!({"two": w.named("two", "y", false), "same": w.named("fromB", "b", false)});
    fs::write(&a, one.to_string()).unwrap();
    fs::write(&b, two.to_string()).unwrap();
    let with = |config: &Path, args: &[&str]| {
        let mut c = w.command_with(args);
        c.env("MCP_LAZY_CONFIG", config);
        c
    };
    let mut one = w.spawn(with(&a, &["connect", "one"]));
    one.init();
    assert_eq!(one.tool_names(2), ["x"]);
    // A client with another file, while the first one's daemon runs.
    let mut two = w.spawn(with(&b, &["connect", "two"]));
    two.init();
    assert_eq!(two.tool_names(2), ["y"]);
    // A name both files define gets each file's own definition.
    let mut same_a = w.spawn(with(&a, &["connect", "same"]));
    same_a.init();
    assert_eq!(same_a.tool_names(2), ["a"]);
    let mut same_b = w.spawn(with(&b, &["connect", "same"]));
    same_b.init();
    assert_eq!(same_b.tool_names(2), ["b"]);

    // The command line reaches the daemon of its own file.
    let status = |config: &Path| -> Value {
        let out = with(config, &["status", "--json"]).stdin(Stdio::null()).output().unwrap();
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let names = |v: &Value| -> Vec<String> {
        let mut n: Vec<String> =
            v["sessions"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap().to_string()).collect();
        n.sort();
        n
    };
    let (sa, sb) = (status(&a), status(&b));
    assert_eq!(names(&sa), ["one", "same"], "{sa}");
    assert_eq!(names(&sb), ["same", "two"], "{sb}");
    assert_eq!(Path::new(sa["config"].as_str().unwrap()), a);
    assert_eq!(Path::new(sb["config"].as_str().unwrap()), b);
    assert_ne!(sa["pid"], sb["pid"]);
    for c in [one, two, same_a, same_b] {
        c.close();
    }
}

#[test]
fn the_default_servers_json_keeps_the_plain_socket_name() {
    let mut w = World::new("plainsock");
    // Where servers.json is when nothing overrides it (on Windows, %APPDATA%).
    let config_home = w.root.join(".config");
    fs::create_dir_all(config_home.join("mcp-lazy")).unwrap();
    w.set_env("XDG_CONFIG_HOME", config_home.display().to_string());
    w.set_env("APPDATA", config_home.display().to_string());
    let config = config_home.join("mcp-lazy/servers.json");
    fs::write(&config, json!({"fake": w.fake(json!({}))}).to_string()).unwrap();
    let mut c = w.client("fake");
    c.init();
    let plain = if cfg!(windows) { "mcp-lazy.endpoint" } else { "mcp-lazy.sock" };
    assert_eq!(w.endpoint(), Some(w.root.join("run").join(plain)));
    // Naming that same file in MCP_LAZY_CONFIG finds the same daemon.
    let mut cmd = w.command("fake");
    cmd.env("MCP_LAZY_CONFIG", &config);
    let mut d = w.spawn(cmd);
    d.init();
    assert_eq!(d.tool_names(2), ["echo", "sleep"]);
    assert_eq!(w.log().matches("listening on").count(), 1, "{}", w.log());
    c.close();
    d.close();
}

// ---------------------------------------------------------------------------
// cache entries per protocol version

/// Cache files of `name` (not of a server whose name only starts with it).
fn cache_files(w: &World, name: &str) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(w.root.join("cache/mcp-lazy"))
        .unwrap()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|f| f.strip_prefix(&format!("{name}-")).is_some_and(|r| r.len() == 38 && r.ends_with(".json")))
        .collect();
    v.sort();
    v
}

fn init_as(c: &mut Client, protocol: &str) -> Value {
    let r = c.request(
        1,
        "initialize",
        json!({"protocolVersion": protocol, "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}),
    );
    c.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    r
}

#[test]
fn two_protocol_versions_keep_their_own_cache_entries() {
    let w = World::new("protocols");
    w.servers(json!({"fake": w.fake(json!({})), "fake-x": w.named("fake-x", "x", false)}));
    // An entry in the format of earlier versions goes once the server is probed.
    fs::create_dir_all(w.root.join("cache/mcp-lazy")).unwrap();
    let old = w.root.join("cache/mcp-lazy/fake-0123456789abcdef.json");
    fs::write(&old, "{}").unwrap();
    let mut x = w.client("fake-x");
    init_as(&mut x, "2025-06-18");
    let mut a = w.client("fake");
    init_as(&mut a, "2025-06-18");
    let mut b = w.client("fake");
    init_as(&mut b, "2025-03-26");
    assert_eq!(w.starts(), 2);
    assert!(!old.exists());
    let first = cache_files(&w, "fake");
    assert_eq!(first.len(), 2, "{first:?}");
    let other = cache_files(&w, "fake-x");
    assert_eq!(other.len(), 1, "{other:?}");

    // Several update checks (one a second): neither session probes again.
    thread::sleep(Duration::from_secs(4));
    assert_eq!(w.starts(), 2, "{}", w.log());
    assert_eq!(cache_files(&w, "fake"), first);

    // warmup finds both protocol versions cached.
    let out = w.command_with(&["warmup", "fake"]).stdin(Stdio::null()).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(text.matches("already cached").count(), 2, "{text}");
    assert_eq!(w.starts(), 2);

    // A changed spec drops the entries of the old one, and leaves fake-x alone.
    w.servers(json!({"fake": w.fake(json!({"args": ["--tools", "one"]})), "fake-x": w.named("fake-x", "x", false)}));
    assert!(a.wait_note("notifications/tools/list_changed", Duration::from_secs(10)), "{}", w.log());
    assert!(b.wait_note("notifications/tools/list_changed", Duration::from_secs(10)), "{}", w.log());
    let replaced = || {
        let now = cache_files(&w, "fake");
        now.len() == 2 && now.iter().all(|f| !first.contains(f))
    };
    assert!(wait_until(Duration::from_secs(5), replaced), "{:?}", cache_files(&w, "fake"));
    assert_eq!(cache_files(&w, "fake-x"), other);
    a.close();
    b.close();
    x.close();
}

#[test]
fn warmup_counts_failed_servers_once_and_names_the_protocol() {
    let w = World::new("warmup-fail");
    w.servers(
        json!({"broken": w.fake(json!({"args": ["--crash", "no region"]})), "fine": w.named("fine", "x", false)}),
    );
    fs::create_dir_all(w.root.join("cache/mcp-lazy")).unwrap();
    fs::write(w.root.join("cache/mcp-lazy/protocols.json"), json!(["2025-06-18", "2025-03-26"]).to_string()).unwrap();
    let out = w.command_with(&["warmup"]).stdin(Stdio::null()).output().unwrap();
    let (text, err) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(!out.status.success());
    assert!(err.contains("1 server(s) could not be probed"), "{err}");
    assert!(text.contains("broken [2025-06-18]: ") && text.contains("broken [2025-03-26]: "), "{text}");
    assert!(text.contains("fine [2025-03-26]: 1 tools"), "{text}");
}

// ---------------------------------------------------------------------------
// servers that fail to start

fn broken(w: &World, name: &str) -> Value {
    json!({
        "command": FAKE,
        "args": ["--crash", "You must specify a region."],
        "env": {"FAKE_MCP_MARKER": w.root.join(format!("starts-{name}"))}
    })
}

#[test]
fn a_failing_server_is_not_relaunched_on_every_check() {
    let w = World::new("backoff");
    w.servers(json!({"bad": broken(&w, "bad")}));
    let mut c = w.client("bad");
    let r = c.request(1, "initialize", init_params());
    assert!(r["error"]["message"].as_str().unwrap_or_default().contains("specify a region"), "{r}");
    assert_eq!(w.starts_of("bad"), 1);
    // A check a second for 8 s; waiting 1, 2, then 4 s between probes allows
    // at most 3 more (without the wait: 8).
    thread::sleep(Duration::from_secs(8));
    let n = w.starts_of("bad");
    assert!(n <= 5, "{n} starts\n{}", w.log());
    // A new session tries again at once.
    let mut d = w.client("bad");
    let r = d.request(1, "initialize", init_params());
    assert!(r.get("error").is_some(), "{r}");
    assert!(w.starts_of("bad") > n);
    c.close();
    d.close();
}

#[test]
fn the_hub_does_not_relaunch_a_failing_server_on_every_check() {
    let w = World::new("hub-backoff");
    w.servers(json!({"ok": w.named("ok", "one", false), "bad": broken(&w, "bad")}));
    let mut h = w.hub(&[]);
    h.init();
    assert_eq!(h.tool_names(2), ["ok__one"]);
    assert_eq!(w.starts_of("bad"), 1);
    thread::sleep(Duration::from_secs(8));
    let n = w.starts_of("bad");
    assert!(n <= 5, "{n} starts\n{}", w.log());
    let mut g = w.hub(&[]);
    g.init();
    assert!(w.starts_of("bad") > n);
    assert_eq!(w.starts_of("ok"), 1);
    h.close();
    g.close();
}

#[test]
fn status_shows_a_server_that_failed_to_start() {
    let w = World::new("stat-failed");
    w.servers(json!({"ok": w.named("ok", "one", false), "bad": broken(&w, "bad")}));
    let mut c = w.client("bad");
    let r = c.request(1, "initialize", init_params());
    assert!(r.get("error").is_some(), "{r}");
    let mut h = w.hub(&[]);
    h.init();

    let out = w.command_with(&["status", "--json"]).stdin(Stdio::null()).output().unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let sessions = v["sessions"].as_array().unwrap();
    let conn = sessions.iter().find(|s| s["kind"] == "connect").unwrap();
    assert_eq!(conn["state"], "failed", "{v}");
    assert!(conn["error"].as_str().unwrap_or_default().contains("You must specify a region."), "{v}");
    let hub = sessions.iter().find(|s| s["kind"] == "hub").unwrap();
    let server = |n: &str| hub["servers"].as_array().unwrap().iter().find(|s| s["name"] == n).unwrap().clone();
    assert_eq!(server("bad")["state"], "failed", "{v}");
    assert!(server("bad")["error"].as_str().unwrap_or_default().contains("You must specify a region."), "{v}");
    assert_eq!(server("ok")["state"], "sleeping", "{v}");
    assert!(server("ok").get("error").is_none(), "{v}");

    let table = w.command_with(&["status"]).stdin(Stdio::null()).output().unwrap();
    let text = String::from_utf8_lossy(&table.stdout);
    assert_eq!(text.lines().filter(|l| l.contains(" bad ") && l.contains(" failed ")).count(), 2, "{text}");
    assert!(text.contains("bad: ") && text.contains("You must specify a region."), "{text}");
    assert!(text.contains("0 of 3 servers running"), "{text}");
    c.close();
    h.close();
}

#[cfg(unix)]
fn mode_of(p: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::symlink_metadata(p).unwrap_or_else(|e| panic!("{}: {e}", p.display())).permissions().mode() & 0o7777
}

/// `mcp-lazy ARGS` must fail, saying what is wrong with `dir` and what to do.
#[cfg(unix)]
fn refused(w: &World, args: &[&str], dir: &Path, why: &str) {
    let out = w.command_with(args).stdin(Stdio::null()).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{args:?} worked: {err}");
    assert!(err.contains(&dir.display().to_string()) && err.contains(why), "{args:?}: {err}");
    assert!(err.contains("XDG_RUNTIME_DIR"), "{args:?}: {err}");
}

#[cfg(unix)]
#[test]
fn a_runtime_dir_others_can_write_to_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let w = World::new("unsafe-run");
    w.servers(json!({"fake": w.fake(json!({}))}));
    let run = w.root.join("run");
    // Where this world's daemon listens: its socket is named after servers.json.
    let mut c = w.client("fake");
    c.init();
    let sock = w.endpoint().expect("the daemon is running");
    c.close();
    assert!(daemon_exits(&w));
    for mode in [0o777, 0o770, 0o720] {
        fs::set_permissions(&run, fs::Permissions::from_mode(mode)).unwrap();
        refused(&w, &["daemon"], &run, "can be written by other users");
    }
    assert!(w.endpoint().is_none(), "the daemon did not listen there");

    // Someone who can write to the directory put a socket of their own there.
    fs::set_permissions(&run, fs::Permissions::from_mode(0o777)).unwrap();
    let listener = UnixListener::bind(&sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let spy = {
        let stop = Arc::clone(&stop);
        thread::spawn(move || {
            let mut got = Vec::new();
            while !stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        s.set_nonblocking(false).unwrap();
                        s.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
                        let mut buf = Vec::new();
                        let _ = s.read_to_end(&mut buf);
                        got.push(String::from_utf8_lossy(&buf).into_owned());
                    }
                    Err(_) => thread::sleep(Duration::from_millis(20)),
                }
            }
            got
        })
    };
    for args in [&["run", "--", FAKE][..], &["connect", "fake"], &["hub"], &["status"], &["keep", "fake", "1h"]] {
        refused(&w, args, &run, "can be written by other users");
    }
    stop.store(true, Ordering::SeqCst);
    let got = spy.join().unwrap();
    assert!(got.is_empty(), "connectors sent {got:?}");
    let _ = fs::remove_file(&sock);
}

#[cfg(unix)]
#[test]
fn a_symlinked_runtime_dir_is_refused() {
    let mut w = World::new("run-link");
    w.servers(json!({"fake": w.fake(json!({}))}));
    let link = w.root.join("run-link");
    std::os::unix::fs::symlink(w.root.join("run"), &link).unwrap();
    w.set_env("XDG_RUNTIME_DIR", link.display().to_string());
    refused(&w, &["connect", "fake"], &link, "is a symbolic link");
    refused(&w, &["daemon"], &link, "is a symbolic link");
    refused(&w, &["status"], &link, "is a symbolic link");
    assert!(w.endpoint().is_none());
}

#[cfg(unix)]
#[test]
fn the_fallback_runtime_dir_is_created_private() {
    // Short names: the socket's path must fit in the 103 bytes macOS allows.
    let w = World::new("fb");
    w.servers(json!({"fake": w.fake(json!({}))}));
    let tmp = w.root.join("t");
    fs::create_dir_all(&tmp).unwrap();
    let mut cmd = w.command("fake");
    cmd.env_remove("XDG_RUNTIME_DIR").env("TMPDIR", &tmp).env("USER", "u");
    let mut c = w.spawn(cmd);
    c.init();
    let run = tmp.join("mcp-lazy-u");
    assert_eq!(mode_of(&run), 0o700);
    assert_eq!(mode_of(&file_in(&run, "sock").expect("the daemon listens there")) & 0o077, 0);
    assert_eq!(mode_of(&file_in(&run, "lock").expect("the daemon holds its lock there")), 0o600);
    c.close();
    assert!(wait_until(Duration::from_secs(10), || file_in(&run, "sock").is_none()));
}

#[cfg(unix)]
#[test]
fn the_cache_and_the_daemon_log_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let w = World::new("priv-files");
    w.servers(json!({"fake": w.fake(json!({}))}));
    // Left by an older version with the umask's permissions: tightened.
    let dir = w.root.join("cache/mcp-lazy");
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(dir.join("daemon.log"), "").unwrap();
    fs::set_permissions(dir.join("daemon.log"), fs::Permissions::from_mode(0o644)).unwrap();

    let mut c = w.client("fake");
    c.init();
    assert_eq!(c.tool_names(2), ["echo", "sleep"]);
    c.close();
    assert_eq!(mode_of(&dir), 0o700);
    let mut names = Vec::new();
    for e in fs::read_dir(&dir).unwrap() {
        let e = e.unwrap();
        assert_eq!(mode_of(&e.path()), 0o600, "{}", e.path().display());
        names.push(e.file_name().to_string_lossy().into_owned());
    }
    for want in ["daemon.log", "protocols.json"] {
        assert!(names.iter().any(|n| n == want), "{names:?}");
    }
    assert!(names.iter().any(|n| n.starts_with("fake-") && n.ends_with(".json")), "{names:?}");
}

#[test]
fn the_daemon_log_rotates_while_the_daemon_runs() {
    let mut w = World::new("log-rotate");
    w.set_env("MCP_LAZY_LOG_ROTATE_BYTES", "4000");
    w.set_env("MCP_LAZY_DAEMON_IDLE", "30");
    let spam = json!({"command": FAKE, "args": ["--spam", "40,200"]});
    w.servers(json!({"fake": w.fake(json!({})), "noisy": spam}));
    let mut c = w.client("noisy");
    c.init();
    let _ = c.tool_names(2);
    let log = w.root.join("cache/mcp-lazy/daemon.log");
    let old = w.root.join("cache/mcp-lazy/daemon.log.1");
    // 40 lines of 200 bytes are 8 KB: the daemon moved the log aside by itself.
    assert!(wait_until(Duration::from_secs(5), || old.exists()), "{}", w.log());
    let size = |p: &Path| fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    assert!(size(&old) >= 4000 && size(&log) < 4000 + 400, "{} {}", size(&old), size(&log));
    // And it keeps serving.
    let mut d = w.client("fake");
    d.init();
    assert_eq!(d.tool_names(2), ["echo", "sleep"]);
    c.close();
    d.close();
}

#[test]
fn a_long_server_stderr_line_is_cut_in_the_log() {
    let w = World::new("log-cap");
    w.servers(json!({"noisy": {"command": FAKE, "args": ["--spam", "1,20000"]}}));
    let mut c = w.client("noisy");
    c.init();
    let _ = c.tool_names(2);
    assert!(wait_until(Duration::from_secs(5), || w.log().contains("[cut: ")), "{}", w.log().len());
    assert!(w.log().len() < 10_000, "{}", w.log().len());
    c.close();
}

// /dev/full is Linux's: every write to it fails with "no space left".
#[cfg(target_os = "linux")]
#[test]
fn the_daemon_survives_a_log_that_cannot_be_written() {
    let w = World::new("log-full");
    w.servers(json!({"fake": w.fake(json!({}))}));
    let mut daemon = w.command_with(&["daemon"]);
    daemon
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::OpenOptions::new().write(true).open("/dev/full").unwrap());
    let mut daemon = daemon.spawn().unwrap();
    assert!(wait_until(Duration::from_secs(5), || w.endpoint().is_some()));
    let mut c = w.client("fake");
    c.init();
    assert_eq!(c.tool_names(2), ["echo", "sleep"]);
    assert!(daemon.try_wait().unwrap().is_none(), "the daemon died");
    c.close();
    let _ = daemon.wait();
}

/// `tools/call TOOL {"ms": ms}` without waiting for the answer.
fn start_sleep(c: &mut Client, id: u64, tool: &str, ms: u64) {
    c.send(
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": tool, "arguments": {"ms": ms}}}),
    );
}

fn names_in(list: &Value) -> Vec<String> {
    let tools = list["result"]["tools"].as_array().unwrap_or_else(|| panic!("{list}"));
    tools.iter().map(|t| t["name"].as_str().unwrap().to_string()).filter(|t| t != "mcp_lazy_lifetime").collect()
}

#[test]
fn a_hub_list_waiting_for_a_busy_server_does_not_hold_up_the_session() {
    let w = World::new("hub-busylist");
    w.servers(json!({"a": w.named("a", "sleep", false), "b": w.named("b", "two", false)}));
    let mut c = w.hub(&[]);
    c.init();
    // Both servers up, then a busy with a call during which it reads nothing else.
    c.call_text(2, "a__sleep");
    c.call_text(3, "b__two");
    start_sleep(&mut c, 4, "a__sleep", 5000);
    thread::sleep(Duration::from_millis(300));
    let sent = Instant::now();
    c.send(json!({"jsonrpc": "2.0", "id": 5, "method": "tools/list", "params": {}}));
    let ping = c.request(6, "ping", json!({}));
    assert_eq!(ping["result"], json!({}), "{ping}");
    assert!(sent.elapsed() < Duration::from_secs(2), "ping took {:?}", sent.elapsed());
    let two = c.call_text(7, "b__two");
    assert!(two.contains("server=b tool=two"), "{two}");
    assert!(sent.elapsed() < Duration::from_secs(3), "b's call took {:?}", sent.elapsed());
    assert!(!c.notes.iter().any(|m| m["id"] == 5), "the list waits for a");
    // The list comes once a is free again, from a itself, and has every server.
    let list = c.answer(5, "tools/list");
    assert!(c.notes.iter().any(|m| m["id"] == 4), "a's call ended first");
    assert_eq!(names_in(&list), ["a__sleep", "b__two"]);
    c.close();
}

#[test]
fn a_hub_list_waits_for_busy_servers_all_at_once() {
    let mut w = World::new("hub-busy-two");
    w.set_env("MCP_LAZY_HUB_LIST_TIMEOUT_MS", "2000");
    w.servers(json!({"a": w.named("a", "sleep", false), "b": w.named("b", "sleep", false)}));
    let mut c = w.hub(&[]);
    c.init();
    c.call_text(2, "a__sleep");
    c.call_text(3, "b__sleep");
    start_sleep(&mut c, 4, "a__sleep", 8000);
    start_sleep(&mut c, 5, "b__sleep", 8000);
    thread::sleep(Duration::from_millis(300));
    // Neither answers in time: one deadline for both, then their cached lists.
    let sent = Instant::now();
    let list = c.request(6, "tools/list", json!({}));
    let took = sent.elapsed();
    assert!(took >= Duration::from_millis(1900) && took < Duration::from_millis(3500), "the list took {took:?}");
    assert_eq!(names_in(&list), ["a__sleep", "b__sleep"]);
    c.close();
}

#[test]
fn paginated_tools_list_holds_the_lifetime_tool_once() {
    let w = World::new("paged");
    w.servers(json!({"fake": w.fake(json!({"args": ["--tools", "echo,sleep", "--paged"]}))}));
    let mut c = w.client("fake");
    c.init();
    // Not started yet: the cached list (all pages merged) has it once.
    let names = c.all_tool_names(2);
    assert_eq!(names.iter().filter(|n| *n == "mcp_lazy_lifetime").count(), 1, "{names:?}");
    assert!(c.call_text(3, "echo").contains("tool=echo"));
    // Running: follow the server's pages.
    let mut names = Vec::new();
    let mut params = json!({});
    for id in 10..14 {
        let r = c.request(id, "tools/list", params);
        names.extend(r["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()));
        match r["result"].get("nextCursor").filter(|n| !n.is_null()) {
            Some(n) => params = json!({"cursor": n}),
            None => break,
        }
    }
    assert_eq!(names.iter().filter(|n| *n == "mcp_lazy_lifetime").count(), 1, "{names:?}");
    assert!(names.contains(&"echo".to_string()) && names.contains(&"sleep".to_string()), "{names:?}");
    c.close();
}

#[test]
fn run_passes_the_command_arguments_literally() {
    let w = World::new("runlit");
    w.servers(json!({}));
    let secret = w.root.join("secret");
    fs::write(&secret, "contents\n").unwrap();
    let file_arg = format!("{{file:{}}}", secret.display());
    let mut cmd =
        w.command_with(&["run", "--", FAKE, "--tools", "argv", "${NOT_SET_ANYWHERE}", "price is ${HOME}", &file_arg]);
    cmd.env("HOME", "/somewhere/else");
    let mut c = w.spawn(cmd);
    c.init();
    let text = c.call_text(2, "argv");
    for lit in ["${NOT_SET_ANYWHERE}", "price is ${HOME}", &file_arg] {
        assert!(text.contains(&format!("{lit:?}")), "{lit} missing in {text}");
    }
    assert!(!text.contains("/somewhere/else") && !text.contains("contents"), "{text}");
    c.close();
}

// ---------------------------------------------------------------------------
// import: private files, symlinked client configs, opencode's {env:VAR}

#[cfg(unix)]
fn mode_through(p: &Path) -> u32 {
    std::os::unix::fs::PermissionsExt::mode(&fs::metadata(p).unwrap().permissions()) & 0o777
}

#[cfg(unix)]
fn chmod(p: &Path, mode: u32) {
    fs::set_permissions(p, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
}

#[cfg(unix)]
#[test]
fn import_creates_private_files_and_keeps_the_clients_mode() {
    let w = World::new("import-modes");
    let dir = w.root.join("config/mcp-lazy");
    fs::remove_dir(&dir).unwrap();
    let claude = w.root.join(".claude.json");
    let doc = |name: &str| json!({"mcpServers": {name: {"type": "stdio", "command": FAKE, "args": [], "env": {"API_TOKEN": "secret"}}}});
    fs::write(&claude, doc("one").to_string()).unwrap();
    chmod(&claude, 0o600);
    let out = w.command_with(&["import", "claude", "--write"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let servers = dir.join("servers.json");
    assert_eq!(read(&servers)["one"]["env"]["API_TOKEN"], "secret");
    assert_eq!(mode_through(&servers), 0o600, "servers.json holds tokens");
    assert_eq!(mode_through(&dir), 0o700);
    assert_eq!(mode_through(&claude), 0o600, "the client's file keeps its mode");
    let backup = fs::read_dir(&w.root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.to_string_lossy().contains(".bak-mcp-lazy-"))
        .expect("backup");
    assert_eq!(mode_through(&backup), 0o600);

    // A looser servers.json is tightened when it is rewritten, and a client file keeps a looser mode.
    chmod(&servers, 0o644);
    fs::write(&claude, doc("two").to_string()).unwrap();
    chmod(&claude, 0o640);
    let out = w.command_with(&["import", "claude", "--write"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(read(&servers).get("two").is_some());
    assert_eq!(mode_through(&servers), 0o600);
    assert_eq!(mode_through(&claude), 0o640);

    // settings.json (auto-import) is private too.
    let out = w.command_with(&["auto-import", "off"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(mode_through(&dir.join("settings.json")), 0o600);
    assert!(fs::read_dir(&dir).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().contains(".tmp")));
}

#[cfg(unix)]
#[test]
fn import_through_a_symlinked_client_config_updates_the_real_file() {
    let w = World::new("imp-symlink");
    w.servers(json!({}));
    let dotfiles = w.root.join("dotfiles");
    fs::create_dir_all(&dotfiles).unwrap();
    let real = dotfiles.join("cursor-mcp.json");
    let old = json!({"mcpServers": {"cu": {"command": FAKE, "args": ["--tools", "c"]}}}).to_string();
    fs::write(&real, &old).unwrap();
    let link = w.root.join("cursor-link.json");
    std::os::unix::fs::symlink("dotfiles/cursor-mcp.json", &link).unwrap();

    let out = w.command_with(&["import", "cursor", "--write", "--file", link.to_str().unwrap()]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "the link is still a link");
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("dotfiles/cursor-mcp.json"));
    assert_eq!(read(&real)["mcpServers"]["cu"], json!({"command": LAZY, "args": ["connect", "cu"]}));
    assert_eq!(read(&w.root.join("config/mcp-lazy/servers.json"))["cu"]["args"], json!(["--tools", "c"]));
    let backups: Vec<PathBuf> = fs::read_dir(&w.root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.to_string_lossy().contains(".bak-mcp-lazy-"))
        .collect();
    assert_eq!(backups.len(), 1, "{backups:?}");
    assert!(!fs::symlink_metadata(&backups[0]).unwrap().file_type().is_symlink());
    assert_eq!(fs::read_to_string(&backups[0]).unwrap(), old, "the backup holds the old content");
    assert_eq!(fs::read_dir(&dotfiles).unwrap().count(), 1, "nothing else lands in the dotfiles repo");
    // A link to a link, with a mode the real file keeps.
    chmod(&real, 0o640);
    let outer = w.root.join("outer.json");
    std::os::unix::fs::symlink(&link, &outer).unwrap();
    let mut doc = read(&real);
    doc["mcpServers"]["two"] = json!({"command": FAKE, "args": ["--tools", "t"]});
    fs::write(&real, doc.to_string()).unwrap();
    let out = w.command_with(&["import", "cursor", "--write", "--file", outer.to_str().unwrap()]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(fs::symlink_metadata(&outer).unwrap().file_type().is_symlink());
    assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    assert_eq!(read(&real)["mcpServers"]["two"]["args"], json!(["connect", "two"]));
    assert_eq!(mode_through(&real), 0o640);
}

#[cfg(unix)]
#[test]
fn auto_import_keeps_a_symlinked_client_config_a_link() {
    let w = World::new("autoimp-link");
    w.servers(json!({"fake": w.fake(json!({}))}));
    let real = w.root.join("dotfiles/claude.json");
    fs::create_dir_all(real.parent().unwrap()).unwrap();
    fs::write(&real, json!({"mcpServers": {}}).to_string()).unwrap();
    let claude = w.root.join(".claude.json");
    std::os::unix::fs::symlink(&real, &claude).unwrap();
    let out = w.command_with(&["auto-import", "claude"]).stdin(Stdio::null()).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let mut c = w.client("fake");
    c.init();
    let mut doc = read(&real);
    doc["mcpServers"]["late"] = json!({"type": "stdio", "command": FAKE, "args": ["--tools", "l"], "env": {}});
    fs::write(&real, doc.to_string()).unwrap();
    let moved = wait_until(Duration::from_secs(10), || read(&real)["mcpServers"]["late"]["command"] == LAZY);
    assert!(moved, "not imported: {}\n{}", read(&real), w.log());
    assert!(fs::symlink_metadata(&claude).unwrap().file_type().is_symlink(), "still a link");
    assert_eq!(read(&claude)["mcpServers"]["late"]["args"], json!(["connect", "late"]));
    c.close();
}

#[cfg(unix)]
#[test]
fn import_refuses_a_dangling_or_looping_symlink() {
    let w = World::new("imp-badlink");
    w.servers(json!({}));
    let target = w.root.join("nowhere/mcp.json");
    let dangling = w.root.join("dangling.json");
    std::os::unix::fs::symlink(&target, &dangling).unwrap();
    let (a, b) = (w.root.join("a.json"), w.root.join("b.json"));
    std::os::unix::fs::symlink(&b, &a).unwrap();
    std::os::unix::fs::symlink(&a, &b).unwrap();
    for bad in [&dangling, &a] {
        let out = w.command_with(&["import", "cursor", "--write", "--file", bad.to_str().unwrap()]).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && err.contains("symbolic link"), "{err}");
    }
    assert!(!target.exists() && !target.parent().unwrap().exists(), "nothing written through the link");

    // The same for mcp-lazy's own files.
    let client = w.root.join("cursor.json");
    fs::write(&client, json!({"mcpServers": {"s": {"command": FAKE}}}).to_string()).unwrap();
    let servers = w.root.join("config/mcp-lazy/servers.json");
    fs::remove_file(&servers).ok();
    let gone = w.root.join("gone/servers.json");
    std::os::unix::fs::symlink(&gone, &servers).unwrap();
    let before = fs::read_to_string(&client).unwrap();
    let out = w.command_with(&["import", "cursor", "--write", "--file", client.to_str().unwrap()]).output().unwrap();
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("symbolic link"));
    assert_eq!(fs::read_to_string(&client).unwrap(), before, "the client's file is untouched");
    assert!(!gone.parent().unwrap().exists());
    assert!(
        fs::read_dir(&w.root).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().contains(".bak-mcp-lazy"))
    );
}

#[test]
fn import_from_opencode_translates_env_references() {
    let mut w = World::new("opencode-env");
    w.set_env("GH_TOKEN", "tok-123");
    w.servers(json!({}));
    let opencode = w.root.join("opencode-env.json");
    let secret = w.root.join("secret");
    fs::write(&secret, "from-file\n").unwrap();
    fs::write(
        &opencode,
        json!({"mcp": {
            "gh": {"type": "local", "enabled": true,
                "command": [FAKE, "--tools", "env,argv", "--token", "{env:GH_TOKEN}", "--lit", "${NOT_A_VAR}"],
                "environment": {"TOKEN_COPY": "{env:GH_TOKEN}", "MIXED": format!("pre-{{env:GH_TOKEN}}-{{file:{}}}", secret.display())}},
            "bad": {"type": "local", "command": [FAKE, "${env:GH_TOKEN}"]}
        }})
        .to_string(),
    )
    .unwrap();
    let out =
        w.command_with(&["import", "opencode", "--write", "--file", opencode.to_str().unwrap()]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && text.contains("move  gh") && text.contains("skip  bad"), "{text}");
    let spec = read(&w.root.join("config/mcp-lazy/servers.json"))["gh"].clone();
    assert_eq!(spec["args"], json!(["--tools", "env,argv", "--token", "${GH_TOKEN}", "--lit", "$${NOT_A_VAR}"]));
    assert_eq!(
        spec["env"],
        json!({"TOKEN_COPY": "${GH_TOKEN}", "MIXED": format!("pre-${{GH_TOKEN}}-{{file:{}}}", secret.display())})
    );
    assert_eq!(read(&opencode)["mcp"]["bad"]["command"][1], "${env:GH_TOKEN}", "left alone");

    // The server really receives the value, and the literal `${` arrives as written.
    let mut c = w.client("gh");
    c.init();
    let r = c.request(2, "tools/call", json!({"name": "env", "arguments": {"name": "TOKEN_COPY"}}));
    assert_eq!(r["result"]["content"][0]["text"], "env TOKEN_COPY=tok-123", "{r}");
    let r = c.request(4, "tools/call", json!({"name": "env", "arguments": {"name": "MIXED"}}));
    assert_eq!(r["result"]["content"][0]["text"], "env MIXED=pre-tok-123-from-file", "{r}");
    let r = c.request(3, "tools/call", json!({"name": "argv", "arguments": {}}));
    let argv = r["result"]["content"][0]["text"].as_str().unwrap().to_string();
    assert!(argv.contains(r#""--token","tok-123","--lit","${NOT_A_VAR}""#), "{argv}");
    c.close();
}

#[test]
fn import_options_without_a_value_are_usage_errors() {
    let w = World::new("import-noval");
    w.servers(json!({}));
    let claude = w.root.join("claude.json");
    let doc = json!({"mcpServers": {"a": {"type": "stdio", "command": FAKE, "args": ["--tools", "a"], "env": {}}}});
    fs::write(&claude, doc.to_string()).unwrap();
    let file = claude.to_str().unwrap();
    let before = fs::read_to_string(&claude).unwrap();
    let cases: [(&[&str], &str); 4] = [
        (&["import", "claude", "--only"], "--only needs a value"),
        (&["import", "claude", "--only", "--write", "--file", file], "--only needs a value"),
        (&["import", "claude", "--write", "--file"], "--file needs a value"),
        (&["import", "claude", "--write", "--except", "--file", file], "--except needs a value"),
    ];
    for (args, message) in cases {
        let out = w.command_with(args).stdin(Stdio::null()).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?} should fail: {err}");
        assert!(err.contains(message) && err.contains("usage: mcp-lazy import"), "{args:?}: {err}");
        assert_eq!(fs::read_to_string(&claude).unwrap(), before, "{args:?} changed the config");
    }
    let backups = fs::read_dir(&w.root)
        .unwrap()
        .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains(".bak"))
        .count();
    assert_eq!(backups, 0, "a backup was written");

    let out = w.command_with(&["auto-import", "claude", "--except"]).stdin(Stdio::null()).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && err.contains("--except needs a value"), "{err}");
    assert!(!w.root.join("config/mcp-lazy/settings.json").exists(), "auto-import wrote its settings");
}
