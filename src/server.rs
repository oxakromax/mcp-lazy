//! One real MCP server process, spoken to over its stdin/stdout.

use crate::log::log;
use crate::proc;
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// What a server name runs, from `servers.json` (or from `mcp-lazy run`).
#[derive(Clone, Debug, PartialEq)]
pub struct Spec {
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<String>,
    /// Files whose change (mtime or size) invalidates the cached lists.
    pub key_files: Vec<String>,
    /// Stop the real server after this long without requests; `None` keeps it
    /// until the client disconnects.
    pub idle_timeout: Option<Duration>,
    /// The whole environment to start from instead of the daemon's own
    /// (`mcp-lazy run` passes the client's). Not part of the cache key.
    pub base_env: Option<BTreeMap<String, String>>,
    /// Offer the `mcp_lazy_lifetime` tool for this server (the default).
    pub lifetime_tool: bool,
    /// Collect server stderr for the daemon log and failure diagnostics.
    pub capture_stderr: bool,
    /// One process for every session that uses it (see `shared.rs`).
    pub shared: bool,
    /// Where to start when `cwd` is not set: the directory of the `connect` or
    /// `hub` that uses it, as the client would have. Not part of the cache key.
    pub session_cwd: Option<String>,
}

pub const DEFAULT_IDLE_SECS: u64 = 1800;
const STDERR_LINES: usize = 20;
const STDERR_LINE_MAX: usize = 400;

/// Expand `${NAME}` (an environment variable; `${NAME:-default}` falls back when unset
/// or empty) and `{file:PATH}` (a file's
/// contents, without the trailing newline; `~/` means the home directory).
/// `$${` and `{{file:` are written as `${` and `{file:` without expanding.
pub fn expand(s: &str, var: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    loop {
        let next_var = rest.find("${");
        let next_file = rest.find("{file:");
        let (at, is_var) = match (next_var, next_file) {
            (None, None) => {
                out.push_str(rest);
                return Ok(out);
            }
            (Some(v), Some(f)) if f < v => (f, false),
            (Some(v), _) => (v, true),
            (None, Some(f)) => (f, false),
        };
        // Escapes: `$${` -> `${`, `{{file:` -> `{file:`.
        if is_var && at > 0 && rest[..at].ends_with('$') {
            out.push_str(&rest[..at - 1]);
            out.push_str("${");
            rest = &rest[at + 2..];
            continue;
        }
        if !is_var && at > 0 && rest[..at].ends_with('{') {
            out.push_str(&rest[..at - 1]);
            out.push_str("{file:");
            rest = &rest[at + 6..];
            continue;
        }
        out.push_str(&rest[..at]);
        let body_start = at + if is_var { 2 } else { 6 };
        let close =
            rest[body_start..].find('}').ok_or_else(|| format!("unclosed `{}` in {s:?}", &rest[at..body_start]))?;
        let body = &rest[body_start..body_start + close];
        if is_var {
            // `${NAME:-default}` uses `default` when NAME is unset or empty.
            let (name, default) = match body.split_once(":-") {
                Some((n, d)) => (n, Some(d)),
                None => (body, None),
            };
            let valid = !name.is_empty()
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                && !name.as_bytes()[0].is_ascii_digit();
            if !valid {
                return Err(format!("`${{{body}}}` is not a variable name"));
            }
            let value = match (var(name).filter(|v| !v.is_empty() || default.is_none()), default) {
                (Some(v), _) => v,
                (None, Some(d)) => d.to_string(),
                (None, None) => return Err(format!("environment variable {name} is not set")),
            };
            out.push_str(&value);
        } else {
            out.push_str(&read_secret_file(body)?);
        }
        rest = &rest[body_start + close + 1..];
    }
}

fn read_secret_file(path: &str) -> Result<String, String> {
    let full = match path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        Some(p) => crate::paths::home()?.join(p).to_string_lossy().into_owned(),
        None => path.to_string(),
    };
    let meta = fs::metadata(&full).map_err(|e| format!("{{file:{path}}}: {e}"))?;
    // On Windows, files under the user profile are private by default (ACLs).
    #[cfg(unix)]
    if std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o077 != 0 {
        log!("warning: {full} can be read by other users; `chmod 600` it");
    }
    #[cfg(not(unix))]
    let _ = meta;
    let text = fs::read_to_string(&full).map_err(|e| format!("{{file:{path}}}: {e}"))?;
    Ok(text.strip_suffix('\n').map(|t| t.strip_suffix('\r').unwrap_or(t)).unwrap_or(&text).to_string())
}

impl Spec {
    /// Parse a servers.json entry, expanding variables from the daemon's environment.
    pub fn from_json(v: &Value) -> Result<Spec, String> {
        Spec::from_json_with(v, &|k| std::env::var(k).ok())
    }

    pub fn from_json_with(v: &Value, var: &dyn Fn(&str) -> Option<String>) -> Result<Spec, String> {
        Spec::parse(v, &|s| expand(s, var))
    }

    /// Parse an entry whose strings are used as written (`mcp-lazy run`).
    pub fn from_json_literal(v: &Value) -> Result<Spec, String> {
        Spec::parse(v, &|s| Ok(s.to_string()))
    }

    fn parse(v: &Value, expand: &dyn Fn(&str) -> Result<String, String>) -> Result<Spec, String> {
        let obj = v.as_object().ok_or("must be an object")?;
        let strings = |key: &str| -> Result<Vec<String>, String> {
            match obj.get(key) {
                None => Ok(Vec::new()),
                Some(Value::Array(a)) => {
                    a.iter().map(|x| x.as_str().map(String::from).ok_or(format!("`{key}` must hold strings"))).collect()
                }
                Some(_) => Err(format!("`{key}` must be an array of strings")),
            }
        };
        let command = obj
            .get("command")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("`command` (a string) is required")?;
        let command = expand(command).map_err(|e| format!("command: {e}"))?;
        let args = strings("args")?
            .iter()
            .map(|a| expand(a))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("args: {e}"))?;
        let mut env = BTreeMap::new();
        if let Some(e) = obj.get("env") {
            for (k, v) in e.as_object().ok_or("`env` must be an object")? {
                let raw = v.as_str().ok_or("`env` values must be strings")?;
                env.insert(k.clone(), expand(raw).map_err(|e| format!("env {k}: {e}"))?);
            }
        }
        let cwd = match obj.get("cwd") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(expand(s).map_err(|e| format!("cwd: {e}"))?),
            Some(_) => return Err("`cwd` must be a string".into()),
        };
        let idle_timeout = match obj.get("idle_timeout") {
            None | Some(Value::Null) => Some(Duration::from_secs(DEFAULT_IDLE_SECS)),
            Some(v) => match v.as_u64() {
                Some(0) => None,
                Some(n) => Some(Duration::from_secs(n)),
                None => return Err("`idle_timeout` must be a whole number of seconds (0 = never)".into()),
            },
        };
        let lifetime_tool = match obj.get("lifetime_tool") {
            None | Some(Value::Null) => true,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err("`lifetime_tool` must be true or false".into()),
        };
        let shared = match obj.get("shared") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err("`shared` must be true or false".into()),
        };
        let capture_stderr = match obj.get("capture_stderr") {
            None | Some(Value::Null) => true,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err("`capture_stderr` must be true or false".into()),
        };
        Ok(Spec {
            command,
            args,
            env,
            cwd,
            key_files: strings("key_files")?,
            idle_timeout,
            base_env: None,
            lifetime_tool,
            capture_stderr,
            shared,
            session_cwd: None,
        })
    }

    /// This entry as used by a session started in `dir`. A shared server cannot
    /// follow one session: without `cwd` it starts in the daemon's directory (home).
    pub fn for_session(mut self, dir: Option<&str>) -> Spec {
        self.session_cwd = if self.shared { None } else { dir.map(String::from) };
        self
    }
}

/// The last lines a server wrote to stderr (each is also logged).
#[derive(Default)]
struct StderrTail {
    lines: Mutex<VecDeque<String>>,
    done: Mutex<bool>,
    ended: Condvar,
}

/// A running server. `stdout` is handed out separately so a pump thread can own it.
pub struct Server {
    child: Arc<Mutex<Child>>,
    /// The server and whatever it started.
    group: Arc<proc::Group>,
    stdin: ChildStdin,
    stderr: Arc<StderrTail>,
}

pub fn spawn(name: &str, spec: &Spec) -> io::Result<(Server, BufReader<ChildStdout>)> {
    // Environment variable names are case-insensitive on Windows (`Path`).
    let path = [Some(&spec.env), spec.base_env.as_ref()]
        .into_iter()
        .flatten()
        .find_map(|e| e.iter().find(|(k, _)| k.eq_ignore_ascii_case("PATH")).map(|(_, v)| v.as_str()));
    let mut cmd = Command::new(proc::program(&spec.command, path));
    if let Some(base) = &spec.base_env {
        cmd.env_clear().envs(base);
    }
    let stderr = if spec.capture_stderr { Stdio::piped() } else { Stdio::null() };
    cmd.args(&spec.args).envs(&spec.env).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(stderr);
    // Its own process group: a signal meant for the daemon does not reach it.
    proc::own_process_group(&mut cmd);
    // The session's directory may be gone by now (a deleted checkout): then the daemon's.
    let session_dir = spec.session_cwd.as_ref().filter(|d| std::path::Path::new(d).is_dir());
    if let Some(dir) = spec.cwd.as_ref().or(session_dir) {
        cmd.current_dir(dir);
    }
    let mut child = cmd.spawn()?;
    let group = Arc::new(proc::Group::of(&child));
    let stdin = child.stdin.take().ok_or_else(|| io::Error::other("no stdin"))?;
    let stdout = child.stdout.take().ok_or_else(|| io::Error::other("no stdout"))?;
    let tail = Arc::new(StderrTail::default());
    if spec.capture_stderr {
        let stderr = child.stderr.take().ok_or_else(|| io::Error::other("no stderr"))?;
        let tail = Arc::clone(&tail);
        let name = name.to_string();
        thread::spawn(move || {
            let mut r = BufReader::new(stderr);
            loop {
                let mut raw = Vec::new();
                match r.read_until(b'\n', &mut raw) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let line = String::from_utf8_lossy(&raw).trim_end().to_string();
                if line.is_empty() {
                    continue;
                }
                log!("[{name}] {}", crate::log::cap_line(&line));
                let mut short: String = line.chars().take(STDERR_LINE_MAX).collect();
                if short.len() < line.len() {
                    short.push('…');
                }
                let mut l = tail.lines.lock().unwrap_or_else(|p| p.into_inner());
                if l.len() == STDERR_LINES {
                    l.pop_front();
                }
                l.push_back(short);
            }
            *tail.done.lock().unwrap_or_else(|p| p.into_inner()) = true;
            tail.ended.notify_all();
        });
    } else {
        *tail.done.lock().unwrap_or_else(|p| p.into_inner()) = true;
    }
    Ok((Server { child: Arc::new(Mutex::new(child)), group, stdin, stderr: tail }, BufReader::new(stdout)))
}

pub fn encode(v: &Value) -> Vec<u8> {
    let mut b = serde_json::to_vec(v).unwrap_or_default();
    b.push(b'\n');
    b
}

impl Server {
    pub fn write_raw(&mut self, line: &[u8]) -> io::Result<()> {
        self.stdin.write_all(line)?;
        self.stdin.flush()
    }

    pub fn send(&mut self, v: &Value) -> io::Result<()> {
        self.write_raw(&encode(v))
    }

    /// Something that kills the server and what it started, from any thread.
    pub fn killer(&self) -> impl FnOnce() + Send + 'static {
        let (child, group) = (Arc::clone(&self.child), Arc::clone(&self.group));
        move || {
            group.kill();
            let _ = child.lock().unwrap_or_else(|p| p.into_inner()).kill();
        }
    }

    pub fn pid(&self) -> u32 {
        self.child.lock().unwrap_or_else(|p| p.into_inner()).id()
    }

    /// The last stderr lines, waiting up to `wait` for a dying server to finish writing them.
    pub fn stderr_tail(&self, wait: Duration) -> Vec<String> {
        let done = self.stderr.done.lock().unwrap_or_else(|p| p.into_inner());
        let _ = self.stderr.ended.wait_timeout_while(done, wait, |d| !*d);
        self.stderr.lines.lock().unwrap_or_else(|p| p.into_inner()).iter().cloned().collect()
    }

    /// `what` went wrong, plus a hint and the server's last stderr lines.
    pub fn explain(&self, what: &str) -> String {
        explain(what, &self.stderr_tail(Duration::from_millis(500)))
    }

    /// Stop the server and everything it started: close its stdin (how MCP
    /// asks a stdio server to leave), give it `STOP_GRACE` to go, then ask the
    /// processes that are left to stop (SIGTERM on Unix), and after
    /// `STOP_TERM_GRACE` kill them. A launcher such as `npx` or `uvx` may exit
    /// while what it started lingers, so the whole group is waited for.
    pub fn finish(self) {
        let Server { child, group, stdin, .. } = self;
        drop(stdin);
        if gone(&child, &group, STOP_GRACE) {
            return;
        }
        group.terminate();
        if gone(&child, &group, STOP_TERM_GRACE) {
            return;
        }
        group.kill();
        let mut c = child.lock().unwrap_or_else(|p| p.into_inner());
        let _ = c.kill();
        let _ = c.wait();
    }
}

/// How long a server gets to leave once its stdin is closed.
const STOP_GRACE: Duration = Duration::from_secs(3);
/// How long it then gets after SIGTERM, before it is killed.
const STOP_TERM_GRACE: Duration = Duration::from_secs(2);

/// Wait up to `within` for the server to exit (reaping it) and its group to empty.
fn gone(child: &Mutex<Child>, group: &proc::Group, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    let mut exited = false;
    loop {
        if !exited {
            let mut c = child.lock().unwrap_or_else(|p| p.into_inner());
            exited = !matches!(c.try_wait(), Ok(None));
        }
        if exited && !group.alive() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// A likely cause, from the error and the server's stderr.
pub fn hint(what: &str, stderr: &[String]) -> Option<&'static str> {
    let all = format!("{what}\n{}", stderr.join("\n")).to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| all.contains(n));
    if has(&["environment variable", "env var", "is not set", "missing required"]) {
        Some("a setting is missing: check `env` for this server in servers.json, or the variable it names")
    } else if has(&["no module named", "cannot find module", "module not found", "modulenotfounderror"]) {
        Some("the server's dependencies are not installed (npm install / pip install / uv sync)")
    } else if has(&[
        "command not found",
        "no such file or directory",
        "enoent",
        "os error 2",
        // Windows
        "os error 3",
        "cannot find the path",
        "cannot find the file",
        "is not recognized as an internal or external command",
    ]) {
        Some(
            "the command or a file it needs was not found: use an absolute path in servers.json (the daemon's PATH may differ from your shell's)",
        )
    } else if has(&["permission denied", "eacces", "os error 13", "access is denied", "os error 5"]) {
        Some("permission denied: check that the command is executable (chmod +x) and the files it uses are readable")
    } else if has(&["unauthorized", "authentication", "invalid token", "invalid api key", "forbidden"]) {
        Some("authentication failed: check the credentials this server uses")
    } else if has(&["address already in use", "eaddrinuse"]) {
        Some("a port the server needs is taken; another copy may be running")
    } else if has(&["the server closed its output"]) {
        Some(if stderr.is_empty() {
            "the server exited during start-up; check its command and environment"
        } else {
            "the server exited during start-up; its stderr below usually says why"
        })
    } else if has(&["did not answer `initialize`"]) {
        Some(
            "the server started but stayed silent: it may be waiting for the network, a login or an answer on its terminal; run its command by hand to see",
        )
    } else {
        None
    }
}

pub fn explain(what: &str, stderr: &[String]) -> String {
    let mut msg = what.to_string();
    if let Some(h) = hint(what, stderr) {
        msg.push_str("\nHint: ");
        msg.push_str(h);
    }
    if !stderr.is_empty() {
        msg.push_str("\nLast lines the server wrote to stderr:");
        for l in stderr {
            msg.push_str("\n  ");
            msg.push_str(l);
        }
    }
    msg
}

/// Read lines until the response with `id`; anything else (logs, notifications) is dropped.
pub fn read_response(out: &mut BufReader<ChildStdout>, id: &str) -> Result<Value, String> {
    let want = Value::from(id);
    loop {
        let mut line = Vec::new();
        match out.read_until(b'\n', &mut line) {
            Ok(0) => return Err("the server closed its output".into()),
            Ok(_) => {}
            Err(e) => return Err(format!("reading from the server: {e}")),
        }
        if let Ok(m) = serde_json::from_slice::<Value>(&line)
            && m.get("id") == Some(&want)
            && (m.get("result").is_some() || m.get("error").is_some())
        {
            return Ok(m);
        }
    }
}

pub fn request(
    server: &mut Server,
    out: &mut BufReader<ChildStdout>,
    id: &str,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    server
        .send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
        .map_err(|e| format!("writing to the server: {e}"))?;
    read_response(out, id)
}

/// Send `initialize` with the client's own params, then `notifications/initialized`.
pub fn handshake(server: &mut Server, out: &mut BufReader<ChildStdout>, init_params: &Value) -> Result<Value, String> {
    let r = request(server, out, "mcp-lazy-init", "initialize", init_params.clone())?;
    if let Some(e) = r.get("error") {
        return Err(format!("initialize failed: {e}"));
    }
    server
        .send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .map_err(|e| format!("writing to the server: {e}"))?;
    Ok(r.get("result").cloned().unwrap_or(Value::Null))
}

/// How a start ended. Whoever moves it on from `Pending` first, under the
/// attempt's lock, decides: the handshake returning, the watchdog (the
/// deadline passed) or `Abort::cancel` (the clients left).
#[derive(Clone, Copy, PartialEq)]
enum Outcome {
    Pending,
    Finished,
    TimedOut,
    Cancelled,
}

type Kill = Box<dyn FnOnce() + Send>;

/// One start in progress: how it ended, and the way to kill its server while
/// `start` is blocked reading the answer to `initialize`.
struct Attempt {
    st: Mutex<(Outcome, Option<Kill>)>,
}

impl Attempt {
    /// Kill the server, so the blocked read sees its output close. Does
    /// nothing once the start has ended some other way.
    fn stop(&self, why: Outcome) {
        let mut st = self.st.lock().unwrap_or_else(|p| p.into_inner());
        if st.0 == Outcome::Pending {
            st.0 = why;
            // Under the lock: `start` reaps the server only after `settle`, so
            // the kill cannot reach a process that got its id afterwards.
            if let Some(kill) = st.1.take() {
                kill();
            }
        }
    }

    /// The handshake returned: from here on nothing kills the server behind
    /// its owner's back. Says how the start ended.
    fn settle(&self) -> Outcome {
        let mut st = self.st.lock().unwrap_or_else(|p| p.into_inner());
        if st.0 == Outcome::Pending {
            st.0 = Outcome::Finished;
        }
        st.1 = None;
        st.0
    }
}

/// Lets another thread give up on the starts of one session, hub server or
/// shared server when its clients have left: `cancel` kills the server of the
/// start in progress and makes every later start fail at once.
#[derive(Default)]
pub struct Abort {
    /// Whether it was cancelled, and the start in progress.
    st: Mutex<(bool, Option<Arc<Attempt>>)>,
}

impl Abort {
    pub fn cancel(&self) {
        let mut st = self.st.lock().unwrap_or_else(|p| p.into_inner());
        st.0 = true;
        if let Some(a) = st.1.take() {
            a.stop(Outcome::Cancelled);
        }
    }

    fn begin(&self, attempt: &Arc<Attempt>) {
        let mut st = self.st.lock().unwrap_or_else(|p| p.into_inner());
        if st.0 {
            attempt.stop(Outcome::Cancelled);
        } else {
            st.1 = Some(Arc::clone(attempt));
        }
    }

    fn end(&self, attempt: &Arc<Attempt>) {
        let mut st = self.st.lock().unwrap_or_else(|p| p.into_inner());
        if st.1.as_ref().is_some_and(|a| Arc::ptr_eq(a, attempt)) {
            st.1 = None;
        }
    }
}

/// Spawn and handshake. Errors carry a hint and the server's last stderr lines.
/// A server that has not answered `initialize` after `timeout`, or whose start
/// `abort` cancels meanwhile, is killed with everything it started.
pub fn start(
    name: &str,
    spec: &Spec,
    init_params: &Value,
    timeout: Duration,
    abort: &Abort,
) -> Result<(Server, BufReader<ChildStdout>, Value), String> {
    let (mut srv, mut out) = spawn(name, spec).map_err(|e| {
        let what = format!("cannot start `{}`: {e}", spec.command);
        explain(&what, &[])
    })?;
    let attempt = Arc::new(Attempt { st: Mutex::new((Outcome::Pending, Some(Box::new(srv.killer())))) });
    abort.begin(&attempt);
    let (done, watchdog) = mpsc::channel::<()>();
    {
        let attempt = Arc::clone(&attempt);
        thread::spawn(move || {
            if let Err(RecvTimeoutError::Timeout) = watchdog.recv_timeout(timeout) {
                attempt.stop(Outcome::TimedOut);
            }
        });
    }
    let shook = handshake(&mut srv, &mut out, init_params);
    drop(done);
    let outcome = attempt.settle();
    abort.end(&attempt);
    let failure = match (outcome, shook) {
        // Killed, even if the answer arrived just as the deadline passed.
        (Outcome::TimedOut, _) => format!("the server did not answer `initialize` within {}s", timeout.as_secs()),
        (Outcome::Cancelled, _) => "the start was cancelled: its client left".to_string(),
        (_, Ok(init)) => return Ok((srv, out, init)),
        (_, Err(e)) => e,
    };
    let msg = srv.explain(&failure);
    srv.finish();
    Err(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_stderr_requires_a_boolean() {
        let v = serde_json::json!({"command":"demo","capture_stderr":"false"});
        assert!(Spec::from_json(&v).unwrap_err().contains("capture_stderr"));
    }

    fn vars(k: &str) -> Option<String> {
        match k {
            "TOKEN" => Some("s3cr3t".into()),
            "HOME_DIR" => Some("/home/me".into()),
            _ => None,
        }
    }

    #[test]
    fn expands_variables_and_escapes() {
        assert_eq!(expand("plain", &vars).unwrap(), "plain");
        assert_eq!(expand("Bearer ${TOKEN}", &vars).unwrap(), "Bearer s3cr3t");
        assert_eq!(expand("${HOME_DIR}/x-${TOKEN}", &vars).unwrap(), "/home/me/x-s3cr3t");
        assert_eq!(expand("cost $${TOKEN}", &vars).unwrap(), "cost ${TOKEN}");
        assert_eq!(expand("{{file:/x}", &vars).unwrap(), "{file:/x}");
        assert!(expand("${MISSING}", &vars).unwrap_err().contains("MISSING is not set"));
        assert_eq!(expand("${MISSING:-fallback}", &vars).unwrap(), "fallback");
        assert_eq!(expand("${TOKEN:-fallback}", &vars).unwrap(), "s3cr3t");
        assert_eq!(expand("${MISSING:-}", &vars).unwrap(), "");
        assert!(expand("${1BAD}", &vars).is_err());
        assert!(expand("${TOKEN", &vars).is_err());
    }

    #[test]
    fn expands_files() {
        let dir = std::env::temp_dir().join(format!("mcpl-secret-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("token");
        fs::write(&f, "abc123\n").unwrap();
        #[cfg(unix)]
        fs::set_permissions(&f, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        let s = format!("key={{file:{}}}", f.display());
        assert_eq!(expand(&s, &vars).unwrap(), "key=abc123");
        assert!(expand("{file:/does/not/exist}", &vars).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hints() {
        assert!(
            hint("cannot start `nope`: No such file or directory (os error 2)", &[]).unwrap().contains("not found")
        );
        assert!(
            hint("the server closed its output", &["ModuleNotFoundError: No module named 'x'".into()])
                .unwrap()
                .contains("dependencies")
        );
        assert!(hint("x", &["Error: API_KEY environment variable is required".into()]).unwrap().contains("setting"));
        // Only a server that wrote to stderr (and has it captured) is sent there.
        let closed = "the server closed its output";
        assert!(hint(closed, &["boom".into()]).unwrap().contains("stderr"));
        assert!(!hint(closed, &[]).unwrap().contains("stderr"));
        assert_eq!(hint("something odd", &[]), None);
        let windows = "cannot start `/nonexistent/x`: The system cannot find the path specified. (os error 3)";
        assert!(hint(windows, &[]).unwrap().contains("not found"));
        assert!(hint("cannot start `x`: Access is denied. (os error 5)", &[]).unwrap().contains("permission"));
    }

    /// An attempt whose kill adds one to the counter.
    fn attempt(kills: &Arc<Mutex<u32>>) -> Arc<Attempt> {
        let kills = Arc::clone(kills);
        let kill: Kill = Box::new(move || *kills.lock().unwrap() += 1);
        Arc::new(Attempt { st: Mutex::new((Outcome::Pending, Some(kill))) })
    }

    #[test]
    fn a_start_ends_one_way_only() {
        let kills = Arc::new(Mutex::new(0));
        // The deadline passes first: the server is killed once, whatever comes after.
        let a = attempt(&kills);
        a.stop(Outcome::TimedOut);
        a.stop(Outcome::Cancelled);
        assert!(a.settle() == Outcome::TimedOut);
        assert_eq!(*kills.lock().unwrap(), 1);
        // The handshake returns first: a late watchdog or cancel leaves the server alone.
        let a = attempt(&kills);
        assert!(a.settle() == Outcome::Finished);
        a.stop(Outcome::TimedOut);
        assert!(a.settle() == Outcome::Finished);
        assert_eq!(*kills.lock().unwrap(), 1);
    }

    #[test]
    fn cancel_ends_the_start_in_progress_and_later_ones() {
        let kills = Arc::new(Mutex::new(0));
        let abort = Abort::default();
        // A start that ended is not touched by a later cancel.
        let ended = attempt(&kills);
        abort.begin(&ended);
        assert!(ended.settle() == Outcome::Finished);
        abort.end(&ended);
        let running = attempt(&kills);
        abort.begin(&running);
        abort.cancel();
        assert!(running.settle() == Outcome::Cancelled);
        assert_eq!(*kills.lock().unwrap(), 1);
        let late = attempt(&kills);
        abort.begin(&late);
        assert!(late.settle() == Outcome::Cancelled);
        assert_eq!(*kills.lock().unwrap(), 2);
    }
}
