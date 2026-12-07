//! `mcp-lazy status` and `mcp-lazy warmup`.

use crate::cache::{self, Cache};
use crate::daemon::{CONTROL_HEADER, STATUS_HEADER, load_all};
use crate::paths::Paths;
use crate::server::Spec;
use crate::transport;
use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::time::Instant;

/// Used when no client has connected yet, so no protocol version is known.
const DEFAULT_PROTOCOL: &str = "2025-06-18";

fn duration(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m {:02}s", s / 60, s % 60),
        s => format!("{}h {:02}m", s / 3600, s % 3600 / 60),
    }
}

fn memory(kb: Option<u64>) -> String {
    match kb {
        Some(kb) if kb >= 1024 * 1024 => format!("{:.1} GB", kb as f64 / 1024.0 / 1024.0),
        Some(kb) => format!("{:.1} MB", kb as f64 / 1024.0),
        None => "-".into(),
    }
}

/// One row of the table: kind, name, then the server's state fields.
fn row(kind: &str, name: &str, v: &Value) -> [String; 7] {
    let running = v["state"] == "running";
    let dash = || "-".to_string();
    let kind = match v["shared_by"].as_u64() {
        Some(n) if v["shared"] == true => format!("{kind}, shared ×{n}"),
        _ if v["shared"] == true => format!("{kind}, shared"),
        _ => kind.to_string(),
    };
    [
        kind,
        name.to_string(),
        v["state"].as_str().unwrap_or("?").to_string(),
        if running { v["pid"].to_string() } else { dash() },
        if running { memory(v["rss_kb"].as_u64()) } else { dash() },
        if running { duration(v["idle_secs"].as_u64().unwrap_or(0)) } else { dash() },
        if running { v["in_flight"].to_string() } else { dash() },
    ]
}

pub fn status(args: &[String]) -> Result<(), String> {
    let as_json = match args {
        [] => false,
        [a] if a == "--json" => true,
        _ => return Err("usage: mcp-lazy status [--json]".into()),
    };
    let paths = Paths::new()?;
    transport::refused(&paths)?;
    let Ok(mut sock) = transport::connect(&paths) else {
        if as_json {
            println!("{}", json!({"running": false}));
        } else {
            println!("The mcp-lazy daemon is not running (no {}).", transport::endpoint(&paths).display());
            println!("It starts by itself when a client connects.");
        }
        return Ok(());
    };
    sock.write_all(format!("{STATUS_HEADER}\n").as_bytes()).map_err(|e| e.to_string())?;
    let mut text = String::new();
    sock.read_to_string(&mut text).map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_str(text.trim()).map_err(|e| format!("unexpected answer from the daemon: {e}"))?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        return Ok(());
    }
    let sessions = v["sessions"].as_array().cloned().unwrap_or_default();
    println!(
        "mcp-lazy daemon {} · pid {} · up {} · {} connection{}",
        v["version"].as_str().unwrap_or("?"),
        v["pid"],
        duration(v["uptime_secs"].as_u64().unwrap_or(0)),
        sessions.len(),
        if sessions.len() == 1 { "" } else { "s" }
    );
    let mut rows: Vec<[String; 7]> = Vec::new();
    // Servers that failed to start: (name, error), shown under the table.
    let mut errors: Vec<(String, String)> = Vec::new();
    let mut total_kb = 0u64;
    // A shared server shows up once per session that uses it: count its memory once.
    let mut counted = std::collections::HashSet::new();
    let mut add = |v: &Value| {
        if counted.insert(v["pid"].as_u64()) || v["pid"].is_null() {
            total_kb += v["rss_kb"].as_u64().unwrap_or(0);
        }
    };
    for s in &sessions {
        let kind = s["kind"].as_str().unwrap_or("?");
        if kind == "hub" {
            for b in s["servers"].as_array().into_iter().flatten() {
                add(b);
                rows.push(row("hub", b["name"].as_str().unwrap_or("?"), b));
                if let Some(e) = b["error"].as_str() {
                    errors.push((b["name"].as_str().unwrap_or("?").to_string(), e.to_string()));
                }
            }
        } else {
            add(s);
            let name = match s["command"].as_str() {
                Some(c) => format!("{} ({c})", s["name"].as_str().unwrap_or("?")),
                None => s["name"].as_str().unwrap_or("?").to_string(),
            };
            rows.push(row(kind, &name, s));
            if let Some(e) = s["error"].as_str() {
                errors.push((name, e.to_string()));
            }
        }
    }
    if rows.is_empty() {
        return Ok(());
    }
    rows.sort_by(|a, b| (a[2] != "running", &a[1]).cmp(&(b[2] != "running", &b[1])));
    let header = ["KIND", "SERVER", "STATE", "PID", "MEMORY", "IDLE", "CALLS"].map(String::from);
    let mut widths = [0usize; 7];
    for r in std::iter::once(&header).chain(rows.iter()) {
        for (w, c) in widths.iter_mut().zip(r) {
            *w = (*w).max(c.chars().count().min(60));
        }
    }
    println!();
    for r in std::iter::once(&header).chain(rows.iter()) {
        let line: Vec<String> = r
            .iter()
            .zip(widths)
            .map(|(c, w)| {
                let c: String = c.chars().take(60).collect();
                format!("{c:<w$}")
            })
            .collect();
        println!("{}", line.join("  ").trim_end());
    }
    if !errors.is_empty() {
        println!();
    }
    for (name, e) in &errors {
        println!("{name}: {}", e.replace('\n', "\n    "));
    }
    let running = rows.iter().filter(|r| r[2] == "running").count();
    println!("\n{running} of {} servers running, {} in total.", rows.len(), memory(Some(total_kb)));
    Ok(())
}

pub fn warmup(args: &[String]) -> Result<(), String> {
    let mut force = false;
    let mut names = Vec::new();
    for a in args {
        match a.as_str() {
            "--force" => force = true,
            a if a.starts_with("--") => {
                return Err(format!("unknown option {a}; usage: mcp-lazy warmup [--force] [NAME...]"));
            }
            a => names.push(a.to_string()),
        }
    }
    let paths = Paths::new()?;
    let all = load_all(&paths)?;
    if names.is_empty() {
        names = all.keys().cloned().collect();
    }
    let mut protocols = cache::known_protocols(&paths.cache_dir);
    if protocols.is_empty() {
        protocols.push(DEFAULT_PROTOCOL.into());
    }
    let cache = Cache::default();
    let mut failed = 0;
    for name in &names {
        let spec = match all.get(name).ok_or_else(|| "not in servers.json".to_string()).and_then(Spec::from_json) {
            Ok(s) => s,
            Err(e) => {
                println!("{name}: {e}");
                failed += 1;
                continue;
            }
        };
        let mut ok = true;
        for protocol in &protocols {
            let proto = if protocols.len() > 1 { format!(" [{protocol}]") } else { String::new() };
            let path = cache::file_for(&paths.cache_dir, name, &spec, protocol);
            if force {
                let _ = fs::remove_file(&path);
            }
            let had = path.exists();
            let params = json!({
                "protocolVersion": protocol,
                "capabilities": {},
                "clientInfo": {"name": "mcp-lazy-warmup", "version": env!("CARGO_PKG_VERSION")}
            });
            let t = Instant::now();
            match cache.load(&paths.cache_dir, name, &spec, &params) {
                Ok(c) => {
                    let count = |m: &str, f: &str| c["lists"][m][f].as_array().map(Vec::len).unwrap_or(0);
                    let what = format!(
                        "{} tools, {} prompts, {} resources",
                        count("tools/list", "tools"),
                        count("prompts/list", "prompts"),
                        count("resources/list", "resources")
                    );
                    let how = if had {
                        "already cached".to_string()
                    } else {
                        format!("probed in {:.1}s", t.elapsed().as_secs_f64())
                    };
                    println!("{name}{proto}: {what} ({how})");
                }
                Err(e) => {
                    ok = false;
                    println!("{name}{proto}: {}", e.replace('\n', "\n    "));
                }
            }
        }
        // Count servers, not probes: one per protocol version.
        failed += usize::from(!ok);
    }
    if failed > 0 {
        return Err(format!("{failed} server(s) could not be probed"));
    }
    Ok(())
}

/// `mcp-lazy keep NAME DURATION` and `mcp-lazy stop NAME`, in every open session that has NAME.
pub fn lifetime(cmd: &str, args: &[String]) -> Result<(), String> {
    let (server, secs) = match (cmd, args) {
        ("keep", [name, dur]) => (name.clone(), crate::lifetime::parse_duration(dur)?.as_secs()),
        ("stop", [name]) => (name.clone(), 0),
        ("keep", _) => return Err("usage: mcp-lazy keep NAME DURATION   (e.g. 90m, 2h; off clears)".into()),
        _ => return Err("usage: mcp-lazy stop NAME".into()),
    };
    let max = crate::lifetime::MAX_EXTEND.as_secs();
    if secs > max {
        return Err(format!("at most {}h", max / 3600));
    }
    let paths = Paths::new()?;
    transport::refused(&paths)?;
    let mut sock = transport::connect(&paths).map_err(|_| "the mcp-lazy daemon is not running".to_string())?;
    let req = json!({"server": server, "action": cmd, "secs": secs});
    sock.write_all(format!("{CONTROL_HEADER}{req}\n").as_bytes()).map_err(|e| e.to_string())?;
    let mut text = String::new();
    sock.read_to_string(&mut text).map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_str(text.trim()).map_err(|e| format!("unexpected answer from the daemon: {e}"))?;
    if let Some(e) = v["error"].as_str() {
        return Err(e.to_string());
    }
    let results = v["results"].as_array().cloned().unwrap_or_default();
    if results.is_empty() {
        return Err(format!("no open session uses {server:?}"));
    }
    let mut failed = 0;
    for (i, r) in results.iter().enumerate() {
        let prefix = if results.len() > 1 { format!("session {}: ", i + 1) } else { String::new() };
        println!("{prefix}{}", r["text"].as_str().unwrap_or(""));
        failed += usize::from(r["ok"] != true);
    }
    if failed > 0 {
        return Err(format!("{failed} of {} sessions refused", results.len()));
    }
    Ok(())
}
