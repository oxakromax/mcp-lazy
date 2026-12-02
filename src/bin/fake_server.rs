//! A tiny MCP server for the integration tests (built with `--features test-support`).
//!
//! `mcp-lazy-fake-server [--tools a,b] [--name N] [--extras] [--crash MSG] [--child FILE] [--ignore-eof]`. Each start
//! appends a line to the file named by FAKE_MCP_MARKER, so tests can count how
//! often it really started.
//! Tools: any listed name answers `pid=<pid> server=<N> tool=<name>`; `sleep`
//! waits `ms` first; `link` also returns a resource link to `fake://N/doc`.
//! `--extras` adds a `greet` prompt, the resource `fake://N/doc` and the
//! template `fake://N/item/{id}`. `--crash MSG` writes MSG to stderr and exits.
//! `--child FILE` starts a child process that only sleeps (like the `node` that
//! `npx` starts) and appends its pid to FILE. `--ignore-eof` keeps running after
//! stdin closes, like a server that does not notice its client left.

use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::process::{Command, Stdio};
use std::{env, fs, thread, time::Duration};

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.iter().any(|a| a == "--linger") {
        loop {
            thread::sleep(Duration::from_secs(60));
        }
    }
    let tools: Vec<String> = args
        .iter()
        .position(|a| a == "--tools")
        .and_then(|i| args.get(i + 1))
        .map(|s| s.split(',').map(String::from).collect())
        .unwrap_or_else(|| vec!["echo".into(), "sleep".into()]);
    let me = args.iter().position(|a| a == "--name").and_then(|i| args.get(i + 1)).cloned();
    let extras = args.iter().any(|a| a == "--extras");
    let label = me.clone().unwrap_or_else(|| "fake".into());
    let doc = format!("fake://{label}/doc");
    if let Some(marker) = env::var_os("FAKE_MCP_MARKER") {
        let mut f = fs::OpenOptions::new().create(true).append(true).open(marker).expect("marker");
        writeln!(f, "start {}", std::process::id()).expect("marker");
    }
    if let Some(msg) = args.iter().position(|a| a == "--crash").and_then(|i| args.get(i + 1)) {
        eprintln!("{msg}");
        std::process::exit(1);
    }
    if let Some(file) = args.iter().position(|a| a == "--child").and_then(|i| args.get(i + 1)) {
        let exe = env::current_exe().expect("current_exe");
        // Never waited for: the test checks that mcp-lazy ends it.
        #[allow(clippy::zombie_processes)]
        let child = Command::new(exe).arg("--linger").stdin(Stdio::null()).spawn().expect("child");
        let mut f = fs::OpenOptions::new().create(true).append(true).open(file).expect("child pid file");
        writeln!(f, "{}", child.id()).expect("child pid file");
    }
    let ignore_eof = args.iter().any(|a| a == "--ignore-eof");
    let stdin = io::stdin();
    let mut out = io::stdout().lock();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(id) = msg.get("id").cloned() else { continue };
        let result = match msg.get("method").and_then(Value::as_str).unwrap_or("") {
            "initialize" => {
                let caps =
                    if extras { json!({"tools": {}, "prompts": {}, "resources": {}}) } else { json!({"tools": {}}) };
                json!({
                    "protocolVersion": msg.pointer("/params/protocolVersion").cloned().unwrap_or(json!("2025-06-18")),
                    "capabilities": caps,
                    "serverInfo": {"name": "fake", "version": "1"},
                    "instructions": match &me { Some(n) => format!("fake server {n}"), None => "fake server".into() }
                })
            }
            "prompts/list" => json!({"prompts": [{"name": "greet", "description": "test prompt"}]}),
            "prompts/get" => json!({"messages": [
                {"role": "user", "content": {"type": "text", "text": format!("hello from {label}")}},
                {"role": "user", "content": {"type": "resource_link", "uri": doc, "name": "doc"}}
            ]}),
            "resources/list" => json!({"resources": [{"uri": doc, "name": "doc"}]}),
            "resources/templates/list" => json!({"resourceTemplates": [
                {"uriTemplate": format!("fake://{label}/item/{{id}}"), "name": "item"}
            ]}),
            "resources/read" => {
                let uri = msg.pointer("/params/uri").and_then(Value::as_str).unwrap_or("");
                json!({"contents": [{"uri": uri, "text": format!("read {uri}")}]})
            }
            "tools/list" => json!({"tools": tools.iter().map(|t| json!({
                "name": t, "description": "test tool", "inputSchema": {"type": "object"}
            })).collect::<Vec<_>>()}),
            "tools/call" => {
                let name = msg.pointer("/params/name").and_then(Value::as_str).unwrap_or("");
                if name == "sleep" {
                    let ms = msg.pointer("/params/arguments/ms").and_then(Value::as_u64).unwrap_or(0);
                    thread::sleep(Duration::from_millis(ms));
                }
                let text = format!("pid={} server={label} tool={name}", std::process::id());
                let mut content = vec![json!({"type": "text", "text": text})];
                if name == "link" {
                    content.push(json!({"type": "resource_link", "uri": doc, "name": "doc"}));
                }
                json!({ "content": content })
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
    if ignore_eof {
        loop {
            thread::sleep(Duration::from_secs(60));
        }
    }
}
