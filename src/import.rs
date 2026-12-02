//! `mcp-lazy import claude [--write] [--only a,b] [--except a,b] [--file PATH]`
//!
//! Moves the user-scope stdio servers of Claude Code (`mcpServers` in
//! ~/.claude.json) into servers.json and points each entry at
//! `mcp-lazy connect NAME`. Without --write it only shows what it would do.

use crate::cache::valid_name;
use crate::log::now_utc;
use crate::paths::Paths;
use serde_json::{json, Map, Value};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn read_json(path: &Path) -> Result<Value, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
}

fn write_json(path: &Path, v: &Value) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let mut text = serde_json::to_string_pretty(v).map_err(|e| e.to_string())?;
    text.push('\n');
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

fn list(arg: Option<String>) -> Option<Vec<String>> {
    arg.map(|s| s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect())
}

pub fn run(args: &[String]) -> Result<(), String> {
    let mut it = args.iter();
    match it.next().map(String::as_str) {
        Some("claude") => {}
        _ => return Err("usage: mcp-lazy import claude [--write] [--only a,b] [--except a,b] [--file PATH]".into()),
    }
    let (mut write, mut only, mut except, mut file) = (false, None, None, None);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--write" => write = true,
            "--only" => only = list(it.next().cloned()),
            "--except" => except = list(it.next().cloned()),
            "--file" => file = it.next().map(PathBuf::from),
            other => return Err(format!("unknown option {other}")),
        }
    }
    let paths = Paths::new()?;
    let home = PathBuf::from(env::var_os("HOME").ok_or("HOME is not set")?);
    let claude_path = file.unwrap_or_else(|| home.join(".claude.json"));
    let exe = env::current_exe().map_err(|e| e.to_string())?;
    let exe_str = exe.to_string_lossy().to_string();

    let mut claude = read_json(&claude_path)?;
    let mut servers = if paths.config.exists() { read_json(&paths.config)? } else { json!({}) };
    let servers_obj = servers.as_object_mut().ok_or("servers.json must hold an object")?;
    let entries = claude
        .get_mut("mcpServers")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| format!("no `mcpServers` in {}", claude_path.display()))?;

    let mut moved = Vec::new();
    for (name, entry) in entries.iter_mut() {
        let skip = |why: &str| println!("  skip  {name}: {why}");
        if only.as_ref().is_some_and(|o| !o.contains(name)) || except.as_ref().is_some_and(|e| e.contains(name)) {
            continue;
        }
        let Some(obj) = entry.as_object() else { continue };
        let kind = obj.get("type").and_then(Value::as_str).unwrap_or("stdio");
        let Some(command) = obj.get("command").and_then(Value::as_str) else {
            skip(&format!("not a stdio server ({kind})"));
            continue;
        };
        if kind != "stdio" {
            skip(&format!("not a stdio server ({kind})"));
            continue;
        }
        if command == exe_str || Path::new(command).file_name().is_some_and(|f| f == "mcp-lazy") {
            skip("already uses mcp-lazy");
            continue;
        }
        if !valid_name(name) {
            skip("name must be letters, digits, '-', '_' or '.'");
            continue;
        }
        if servers_obj.contains_key(name) {
            skip("already in servers.json (remove it there to import again)");
            continue;
        }
        let mut spec = Map::new();
        spec.insert("command".into(), json!(command));
        spec.insert("args".into(), obj.get("args").cloned().unwrap_or_else(|| json!([])));
        if let Some(env) = obj.get("env").filter(|e| e.as_object().is_some_and(|o| !o.is_empty())) {
            spec.insert("env".into(), env.clone());
        }
        let command = command.to_string();
        servers_obj.insert(name.clone(), Value::Object(spec));
        *entry = json!({"type": "stdio", "command": exe_str, "args": ["connect", name], "env": {}});
        println!("  move  {name}: {command}");
        moved.push(name.clone());
    }

    if moved.is_empty() {
        println!("Nothing to import.");
        return Ok(());
    }
    if !write {
        println!("\nDry run: run again with --write to apply ({} servers).", moved.len());
        return Ok(());
    }
    let backup = claude_path.with_extension(format!("json.bak-mcp-lazy-{}", now_utc().replace([' ', ':'], "-")));
    fs::copy(&claude_path, &backup).map_err(|e| format!("backup {}: {e}", backup.display()))?;
    write_json(&paths.config, &servers)?;
    write_json(&claude_path, &claude)?;
    println!(
        "\nMoved {} servers to {}.\nBackup of the old file: {}\nRestart your Claude Code sessions to use them.",
        moved.len(),
        paths.config.display(),
        backup.display()
    );
    Ok(())
}
