//! A tiny MCP server for the integration tests (built with `--features test-support`).
//!
//! `mcp-lazy-fake-server [--tools a,b]`. Each start appends a line to the file
//! named by FAKE_MCP_MARKER, so tests can count how often it really started.
//! Tools: any listed name echoes `pid=<pid>`; `sleep` waits `ms` first.

use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::{env, fs, thread, time::Duration};

fn main() {
    let args: Vec<String> = env::args().collect();
    let tools: Vec<String> = args
        .iter()
        .position(|a| a == "--tools")
        .and_then(|i| args.get(i + 1))
        .map(|s| s.split(',').map(String::from).collect())
        .unwrap_or_else(|| vec!["echo".into(), "sleep".into()]);
    if let Some(marker) = env::var_os("FAKE_MCP_MARKER") {
        let mut f = fs::OpenOptions::new().create(true).append(true).open(marker).expect("marker");
        writeln!(f, "start {}", std::process::id()).expect("marker");
    }
    let stdin = io::stdin();
    let mut out = io::stdout().lock();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(id) = msg.get("id").cloned() else { continue };
        let result = match msg.get("method").and_then(Value::as_str).unwrap_or("") {
            "initialize" => json!({
                "protocolVersion": msg.pointer("/params/protocolVersion").cloned().unwrap_or(json!("2025-06-18")),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fake", "version": "1"},
                "instructions": "fake server"
            }),
            "tools/list" => json!({"tools": tools.iter().map(|t| json!({
                "name": t, "description": "test tool", "inputSchema": {"type": "object"}
            })).collect::<Vec<_>>()}),
            "tools/call" => {
                let name = msg.pointer("/params/name").and_then(Value::as_str).unwrap_or("");
                if name == "sleep" {
                    let ms = msg.pointer("/params/arguments/ms").and_then(Value::as_u64).unwrap_or(0);
                    thread::sleep(Duration::from_millis(ms));
                }
                json!({"content": [{"type": "text", "text": format!("pid={}", std::process::id())}]})
            }
            "ping" => json!({}),
            other => {
                let e = json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": other}});
                writeln!(out, "{e}").ok();
                out.flush().ok();
                continue;
            }
        };
        writeln!(out, "{}", json!({"jsonrpc": "2.0", "id": id, "result": result})).ok();
        out.flush().ok();
    }
}
