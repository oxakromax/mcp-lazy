//! `mcp-lazy connect NAME`: what the MCP client runs.
//!
//! Joins the client's stdin/stdout to the daemon's socket and names the server
//! it wants. Starts the daemon when it is not running. Uses a couple of MB.

use crate::daemon::{RUN_HEADER, SESSION_LINE};
use crate::log;
use crate::paths::Paths;
use crate::transport::{self, Stream};
use crate::{proc, update};
use serde_json::json;
use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

fn start_daemon(paths: &Paths) -> Result<(), String> {
    let exe = env::current_exe().map_err(|e| format!("cannot find my own executable: {e}"))?;
    crate::paths::private_dir(&paths.cache_dir).map_err(|e| e.to_string())?;
    if fs::metadata(&paths.log).map(|m| m.len() > log::rotate_bytes()).unwrap_or(false) {
        let _ = fs::rename(&paths.log, log::rotated(&paths.log));
    }
    let log = crate::paths::open_private(&paths.log, OpenOptions::new().create(true).append(true))
        .map_err(|e| e.to_string())?;
    let log2 = log.try_clone().map_err(|e| e.to_string())?;
    let mut cmd = Command::new(exe);
    // The daemon rotates the file itself (`log::own_file`); stderr stays on it for panics.
    cmd.arg("daemon").env("MCP_LAZY_LOG_OWN", "1").stdin(Stdio::null()).stdout(log).stderr(log2);
    if env::var_os("MCP_LAZY_CONFIG").is_some_and(|v| !v.is_empty()) {
        // Made absolute: the daemon leaves this directory (see `daemon::run`).
        cmd.env("MCP_LAZY_CONFIG", &paths.config);
    }
    // Detached, so it outlives the client that started it.
    proc::spawn_detached(&mut cmd).map_err(|e| format!("cannot start the daemon: {e}"))?;
    Ok(())
}

fn connect(paths: &Paths) -> Result<Stream, String> {
    // Starting a daemon would not make an unsafe runtime directory safe.
    transport::refused(paths)?;
    if let Ok(s) = transport::connect(paths) {
        return Ok(s);
    }
    start_daemon(paths)?;
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut started = Instant::now();
    loop {
        thread::sleep(Duration::from_millis(25));
        transport::refused(paths)?;
        match transport::connect(paths) {
            Ok(s) => return Ok(s),
            Err(e) if Instant::now() >= deadline => {
                return Err(format!("cannot reach the daemon at {}: {e}", transport::endpoint(paths).display()));
            }
            // A daemon that was retiring may have held the lock when ours
            // started; extra daemons exit at once, so just try again.
            Err(_) if started.elapsed() >= Duration::from_secs(2) => {
                start_daemon(paths)?;
                started = Instant::now();
            }
            Err(_) => {}
        }
    }
}

pub fn run(name: &str) -> Result<(), String> {
    // The directory goes on a line of its own after the name: a daemon older than
    // this line drops it (it is not JSON, and no server runs yet) and serves `NAME`.
    let session = json!({ "cwd": cwd() });
    run_with(&format!("{name}\n{SESSION_LINE}{session}\n"), name)
}

/// This process's working directory, where the daemon starts servers that set no `cwd`.
pub fn cwd() -> Option<String> {
    env::current_dir().ok().map(|d| d.to_string_lossy().into_owned())
}

/// Join stdin/stdout to the daemon after sending `header` (one line naming
/// what this connection is for). `label` names it in error messages.
pub fn run_with(header: &str, label: &str) -> Result<(), String> {
    let paths = Paths::new()?;
    let sock = Arc::new(connect(&paths)?);
    update::check_in_background(&paths);
    (&*sock).write_all(header.as_bytes()).map_err(|e| format!("the daemon closed the connection: {e}"))?;

    // client -> daemon; end of stdin becomes a write shutdown. Both directions
    // use the one socket: on Windows, a `try_clone` duplicate of a socket from
    // a non-blocking connect can fail `shutdown` with "not connected", and the
    // daemon would never see the client go.
    let to_daemon = Arc::clone(&sock);
    thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if (&*to_daemon).write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            }
        }
        if to_daemon.shutdown(Shutdown::Write).is_err() {
            // The daemon cannot be told that the client is gone: closing the
            // connection, by exiting, is the only way left to tell it.
            std::process::exit(0);
        }
    });

    // daemon -> client; ends when the daemon closes.
    let mut stdout = io::stdout().lock();
    let mut buf = vec![0u8; 64 * 1024];
    let mut received = 0usize;
    loop {
        match (&*sock).read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                received += n;
                if stdout.write_all(&buf[..n]).and_then(|_| stdout.flush()).is_err() {
                    break;
                }
            }
        }
    }
    if received == 0 {
        return Err(format!("the daemon closed the connection for {label:?}; see {}", paths.log.display()));
    }
    Ok(())
}

/// `mcp-lazy run [--idle-timeout SECS] [--] COMMAND [ARGS...]`: lazy-start a
/// server given right in the client's config, without servers.json. The
/// server starts with this process's environment and working directory.
pub fn run_adhoc(args: &[String]) -> Result<(), String> {
    let mut idle: Option<u64> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--" => {
                i += 1;
                break;
            }
            "--idle-timeout" => {
                let v = args.get(i + 1).ok_or("--idle-timeout needs a number of seconds")?;
                idle = Some(v.parse().map_err(|_| format!("--idle-timeout: {v:?} is not a number of seconds"))?);
                i += 2;
            }
            a if a.starts_with("--") => return Err(format!("unknown option {a} (put the server's command after --)")),
            _ => break,
        }
    }
    let rest = &args[i..];
    let (command, cmd_args) =
        rest.split_first().ok_or("usage: mcp-lazy run [--idle-timeout SECS] [--] COMMAND [ARGS...]")?;
    let env: BTreeMap<String, String> =
        env::vars_os().map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned())).collect();
    let mut req = json!({
        "command": command,
        "args": cmd_args,
        "cwd": env::current_dir().ok().map(|d| d.to_string_lossy().into_owned()),
        "env": env,
    });
    if let Some(s) = idle {
        req["idle_timeout"] = json!(s);
    }
    run_with(&format!("{RUN_HEADER}{req}\n"), command)
}
