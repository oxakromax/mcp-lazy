//! One real MCP server process, spoken to over its stdin/stdout.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// What a server name runs, from `servers.json`.
#[derive(Clone, Debug)]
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
}

pub const DEFAULT_IDLE_SECS: u64 = 1800;

impl Spec {
    pub fn from_json(v: &Value) -> Result<Spec, String> {
        let obj = v.as_object().ok_or("must be an object")?;
        let strings = |key: &str| -> Result<Vec<String>, String> {
            match obj.get(key) {
                None => Ok(Vec::new()),
                Some(Value::Array(a)) => a
                    .iter()
                    .map(|x| x.as_str().map(String::from).ok_or(format!("`{key}` must hold strings")))
                    .collect(),
                Some(_) => Err(format!("`{key}` must be an array of strings")),
            }
        };
        let command = obj
            .get("command")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("`command` (a string) is required")?
            .to_string();
        let mut env = BTreeMap::new();
        if let Some(e) = obj.get("env") {
            for (k, v) in e.as_object().ok_or("`env` must be an object")? {
                env.insert(k.clone(), v.as_str().ok_or("`env` values must be strings")?.to_string());
            }
        }
        let cwd = match obj.get("cwd") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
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
        Ok(Spec { command, args: strings("args")?, env, cwd, key_files: strings("key_files")?, idle_timeout })
    }
}

/// A running server. `stdout` is handed out separately so a pump thread can own it.
pub struct Server {
    child: Arc<Mutex<Child>>,
    stdin: ChildStdin,
}

pub fn spawn(spec: &Spec) -> io::Result<(Server, BufReader<ChildStdout>)> {
    let mut cmd = Command::new(&spec.command);
    cmd.args(&spec.args)
        .envs(&spec.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        // Its own process group: a signal meant for the daemon does not reach it.
        .process_group(0);
    if let Some(dir) = &spec.cwd {
        cmd.current_dir(dir);
    }
    let mut child = cmd.spawn()?;
    let stdin = child.stdin.take().ok_or_else(|| io::Error::other("no stdin"))?;
    let stdout = child.stdout.take().ok_or_else(|| io::Error::other("no stdout"))?;
    Ok((Server { child: Arc::new(Mutex::new(child)), stdin }, BufReader::new(stdout)))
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

    pub fn killer(&self) -> Arc<Mutex<Child>> {
        Arc::clone(&self.child)
    }

    /// Close stdin, give the server a few seconds to leave, then kill it.
    pub fn finish(self) {
        let Server { child, stdin } = self;
        drop(stdin);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut c = match child.lock() {
                Ok(c) => c,
                Err(p) => p.into_inner(),
            };
            match c.try_wait() {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) if Instant::now() >= deadline => {
                    let _ = c.kill();
                    let _ = c.wait();
                    return;
                }
                Ok(None) => {}
            }
            drop(c);
            thread::sleep(Duration::from_millis(50));
        }
    }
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
        if let Ok(m) = serde_json::from_slice::<Value>(&line) {
            if m.get("id") == Some(&want) && (m.get("result").is_some() || m.get("error").is_some()) {
                return Ok(m);
            }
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
