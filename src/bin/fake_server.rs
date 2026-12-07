//! A tiny MCP server for the integration tests (built with `--features test-support`).
//!
//! `mcp-lazy-fake-server [--tools a,b] [--name N] [--extras] [--crash MSG] [--child FILE] [--ignore-eof]`. Each start
//! appends a line to the file named by FAKE_MCP_MARKER, so tests can count how
//! often it really started.
//! Tools: any listed name answers `pid=<pid> server=<N> tool=<name>`; `sleep`
//! waits `ms` first; `link` also returns a resource link to `fake://N/doc`;
//! `ask` sends the client the request `method` (default `sampling/createMessage`)
//! and answers with what came back; `progress` sends a progress notification
//! for the call's progress token first; `burst` sends `count` notifications of
//! `bytes` each first: progress for the call's token, else log messages;
//! `touch` sends `notifications/resources/updated` for every subscribed resource first;
//! `exit` ends the process without answering.
//! `resources/subscribe` and `resources/unsubscribe` are appended to the file
//! named by FAKE_MCP_LOG as `<pid> <method> <uri>`.
//! `--paged` lists the tools in two pages.
//! Tool `env` (argument `name`) answers `env NAME=value` and `argv` the server's arguments.
//! `--extras` adds a `greet` prompt, the resource `fake://N/doc` and the
//! template `fake://N/item/{id}`. `--crash MSG` writes MSG to stderr and exits.
//! `--slow-start MS` waits that long before serving.
//! `--spam N,LEN` writes N stderr lines of LEN bytes at start.
//! `--child FILE` starts a child process that only sleeps (like the `node` that
//! `npx` starts) and appends its pid to FILE. `--ignore-eof` keeps running after
//! stdin closes, like a server that does not notice its client left.

use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::process::{Command, Stdio};
use std::{collections::BTreeSet, env, fs, thread, time::Duration};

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
    // `--slow-start MS`: a server that takes a while before it reads anything.
    if let Some(ms) = args.iter().position(|a| a == "--slow-start").and_then(|i| args.get(i + 1)) {
        thread::sleep(Duration::from_millis(ms.parse().expect("--slow-start MS")));
    }
    if let Some(msg) = args.iter().position(|a| a == "--crash").and_then(|i| args.get(i + 1)) {
        eprintln!("{msg}");
        std::process::exit(1);
    }
    // `--spam N,LEN`: N stderr lines of LEN bytes each, then serve as usual.
    if let Some((n, len)) =
        args.iter().position(|a| a == "--spam").and_then(|i| args.get(i + 1)).and_then(|v| v.split_once(','))
    {
        let (n, len): (usize, usize) = (n.parse().expect("--spam N"), len.parse().expect("--spam LEN"));
        for _ in 0..n {
            eprintln!("{}", "x".repeat(len));
        }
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
    let mut lines = stdin.lock().lines();
    let mut asked = 0;
    let mut subscribed: BTreeSet<String> = BTreeSet::new();
    while let Some(line) = lines.next() {
        let Ok(line) = line else { break };
        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(id) = msg.get("id").cloned() else { continue };
        // `--hang-init FILE`: `initialize` is not answered while FILE exists,
        // like a server waiting for the network or a login.
        let hang = args.iter().position(|a| a == "--hang-init").and_then(|i| args.get(i + 1));
        while msg["method"] == "initialize" && hang.is_some_and(|f| fs::metadata(f).is_ok()) {
            thread::sleep(Duration::from_millis(50));
        }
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
            method @ ("resources/subscribe" | "resources/unsubscribe") => {
                let uri = msg.pointer("/params/uri").and_then(Value::as_str).unwrap_or("").to_string();
                if let Some(log) = env::var_os("FAKE_MCP_LOG") {
                    let mut f = fs::OpenOptions::new().create(true).append(true).open(log).expect("log");
                    writeln!(f, "{} {method} {uri}", std::process::id()).expect("log");
                }
                if method == "resources/subscribe" {
                    subscribed.insert(uri);
                } else {
                    subscribed.remove(&uri);
                }
                json!({})
            }
            "tools/list" => {
                // `--paged`: the first tool alone, then the rest behind `nextCursor`.
                let second = msg.pointer("/params/cursor").is_some();
                let at = if args.iter().any(|a| a == "--paged") { 1.min(tools.len()) } else { 0 };
                let page = if second {
                    &tools[at..]
                } else if at > 0 {
                    &tools[..at]
                } else {
                    &tools[..]
                };
                let mut r = json!({"tools": page.iter().map(|t| json!({
                    "name": t, "description": "test tool", "inputSchema": {"type": "object"}
                })).collect::<Vec<_>>()});
                if at > 0 && !second {
                    r["nextCursor"] = json!("page2");
                }
                r
            }
            // `env` answers the value of the variable `name` the server runs with, `argv` its arguments.
            "tools/call" if matches!(msg.pointer("/params/name").and_then(Value::as_str), Some("env" | "argv")) => {
                let text = if msg.pointer("/params/name") == Some(&json!("env")) {
                    let var = msg.pointer("/params/arguments/name").and_then(Value::as_str).unwrap_or("");
                    format!("env {var}={}", env::var(var).unwrap_or_else(|_| "<unset>".into()))
                } else {
                    format!("argv {}", json!(&args[1..]))
                };
                json!({"content": [{"type": "text", "text": text}]})
            }
            "tools/call" => {
                let name = msg.pointer("/params/name").and_then(Value::as_str).unwrap_or("");
                if name == "ask" {
                    asked += 1;
                    let ask_id = format!("srv-{asked}");
                    let method = msg
                        .pointer("/params/arguments/method")
                        .and_then(Value::as_str)
                        .unwrap_or("sampling/createMessage");
                    writeln!(out, "{}", json!({"jsonrpc": "2.0", "id": ask_id, "method": method, "params": {}})).ok();
                    out.flush().ok();
                    let mut answer = Value::Null;
                    for l in lines.by_ref() {
                        let Ok(l) = l else { break };
                        let Ok(m) = serde_json::from_str::<Value>(&l) else { continue };
                        if m["id"] == json!(ask_id) && m.get("method").is_none() {
                            answer = m;
                            break;
                        }
                    }
                    let text = format!("pid={} answer={}", std::process::id(), answer);
                    writeln!(
                        out,
                        "{}",
                        json!({"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text", "text": text}]}})
                    )
                    .ok();
                    out.flush().ok();
                    continue;
                }
                // `cwd` answers with the directory the server runs in.
                if name == "cwd" {
                    let dir = env::current_dir().map(|d| d.display().to_string()).unwrap_or_default();
                    let content = json!([{"type": "text", "text": dir}]);
                    writeln!(out, "{}", json!({"jsonrpc": "2.0", "id": id, "result": {"content": content}})).ok();
                    out.flush().ok();
                    continue;
                }
                if let (true, Some(token)) = (name == "progress", msg.pointer("/params/_meta/progressToken")) {
                    let note = json!({"jsonrpc": "2.0", "method": "notifications/progress",
                        "params": {"progressToken": token, "progress": 1, "total": 2}});
                    writeln!(out, "{note}").ok();
                }
                if name == "burst" {
                    let arg = |k: &str| msg.pointer(&format!("/params/arguments/{k}")).and_then(Value::as_u64);
                    let fill = "x".repeat(arg("bytes").unwrap_or(1024) as usize);
                    for n in 0..arg("count").unwrap_or(1) {
                        let note = match msg.pointer("/params/_meta/progressToken") {
                            Some(token) => json!({"jsonrpc": "2.0", "method": "notifications/progress",
                                "params": {"progressToken": token, "progress": n, "message": fill}}),
                            None => json!({"jsonrpc": "2.0", "method": "notifications/message",
                                "params": {"level": "info", "data": {"n": n, "fill": fill}}}),
                        };
                        writeln!(out, "{note}").ok();
                    }
                }
                if name == "exit" {
                    std::process::exit(0);
                }
                if name == "touch" {
                    for uri in &subscribed {
                        let note = json!({"jsonrpc": "2.0", "method": "notifications/resources/updated",
                            "params": {"uri": uri}});
                        writeln!(out, "{note}").ok();
                    }
                }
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
