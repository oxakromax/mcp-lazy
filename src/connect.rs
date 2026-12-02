//! `mcp-lazy connect NAME`: what the MCP client runs.
//!
//! Joins the client's stdin/stdout to the daemon's socket and names the server
//! it wants. Starts the daemon when it is not running. Uses a couple of MB.

use crate::paths::Paths;
use crate::transport::{self, Stream};
use crate::{proc, update};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const LOG_ROTATE_BYTES: u64 = 5 * 1024 * 1024;

fn start_daemon(paths: &Paths) -> Result<(), String> {
    let exe = env::current_exe().map_err(|e| format!("cannot find my own executable: {e}"))?;
    fs::create_dir_all(&paths.cache_dir).map_err(|e| e.to_string())?;
    if fs::metadata(&paths.log).map(|m| m.len() > LOG_ROTATE_BYTES).unwrap_or(false) {
        let _ = fs::rename(&paths.log, paths.log.with_extension("log.1"));
    }
    let log = OpenOptions::new().create(true).append(true).open(&paths.log).map_err(|e| e.to_string())?;
    let log2 = log.try_clone().map_err(|e| e.to_string())?;
    let mut cmd = Command::new(exe);
    cmd.arg("daemon").stdin(Stdio::null()).stdout(log).stderr(log2);
    // Detached, so it outlives the client that started it.
    proc::spawn_detached(&mut cmd).map_err(|e| format!("cannot start the daemon: {e}"))?;
    Ok(())
}

fn connect(paths: &Paths) -> Result<Stream, String> {
    if let Ok(s) = transport::connect(paths) {
        return Ok(s);
    }
    start_daemon(paths)?;
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut started = Instant::now();
    loop {
        thread::sleep(Duration::from_millis(25));
        match transport::connect(paths) {
            Ok(s) => return Ok(s),
            Err(e) if Instant::now() >= deadline => {
                return Err(format!("cannot reach the daemon at {}: {e}", transport::endpoint(paths).display()))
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
    run_with(&format!("{name}\n"), name)
}

/// Join stdin/stdout to the daemon after sending `header` (one line naming
/// what this connection is for). `label` names it in error messages.
pub fn run_with(header: &str, label: &str) -> Result<(), String> {
    let paths = Paths::new()?;
    let sock = connect(&paths)?;
    update::check_in_background(&paths);
    let mut to_daemon = sock.try_clone().map_err(|e| e.to_string())?;
    to_daemon.write_all(header.as_bytes()).map_err(|e| format!("the daemon closed the connection: {e}"))?;

    // client -> daemon; end of stdin becomes a write shutdown.
    thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if to_daemon.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            }
        }
        let _ = to_daemon.shutdown(Shutdown::Write);
    });

    // daemon -> client; ends when the daemon closes.
    let mut from_daemon = sock;
    let mut stdout = io::stdout().lock();
    let mut buf = vec![0u8; 64 * 1024];
    let mut received = 0usize;
    loop {
        match from_daemon.read(&mut buf) {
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
