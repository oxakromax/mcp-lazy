//! `mcp-lazy import CLIENT [--write] [--only a,b] [--except a,b] [--file PATH]`
//!
//! Moves a client's user-level stdio servers into servers.json and points each
//! of its entries at `mcp-lazy connect NAME`, or removes the entry when an
//! `mcp-lazy hub` entry of the same client already serves it. Without --write
//! it only shows what it would do. Clients: `claude` (~/.claude.json), `gemini`
//! (~/.gemini/settings.json), `opencode` (~/.config/opencode/opencode.json),
//! and the editors `cursor`, `vscode`, `antigravity` and `windsurf`.
//!
//! The same code runs from the daemon for `auto_import` (see settings.json):
//! quietly, keeping one rolling backup, and only writing the client's file if
//! nobody changed it while mcp-lazy was working on it.

use crate::args::need_value;
use crate::cache::valid_name;
use crate::hub::Selection;
use crate::log::now_utc;
use crate::paths::Paths;
use serde_json::{Map, Value, json};
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Client {
    Claude,
    Gemini,
    Opencode,
    Cursor,
    Vscode,
    Antigravity,
    Windsurf,
}

/// Every client `import` and `auto-import` know, for messages.
pub const CLIENT_NAMES: &str = "claude, gemini, opencode, cursor, vscode, antigravity or windsurf";

impl Client {
    pub fn parse(s: &str) -> Option<Client> {
        match s {
            "claude" | "claude-code" => Some(Client::Claude),
            "gemini" | "gemini-cli" => Some(Client::Gemini),
            "opencode" => Some(Client::Opencode),
            "cursor" => Some(Client::Cursor),
            "vscode" | "code" | "vs-code" => Some(Client::Vscode),
            "antigravity" => Some(Client::Antigravity),
            "windsurf" => Some(Client::Windsurf),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Client::Claude => "claude",
            Client::Gemini => "gemini",
            Client::Opencode => "opencode",
            Client::Cursor => "cursor",
            Client::Vscode => "vscode",
            Client::Antigravity => "antigravity",
            Client::Windsurf => "windsurf",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Client::Claude => "Claude Code",
            Client::Gemini => "Gemini CLI",
            Client::Opencode => "opencode",
            Client::Cursor => "Cursor",
            Client::Vscode => "VS Code",
            Client::Antigravity => "Antigravity",
            Client::Windsurf => "Windsurf",
        }
    }

    pub fn default_path(self) -> Result<PathBuf, String> {
        let home = crate::paths::home()?;
        let config = env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()).map(PathBuf::from);
        Ok(match self {
            Client::Claude => home.join(".claude.json"),
            Client::Gemini => home.join(".gemini/settings.json"),
            Client::Opencode => config.unwrap_or_else(|| home.join(".config")).join("opencode/opencode.json"),
            Client::Cursor => home.join(".cursor/mcp.json"),
            Client::Windsurf => home.join(".codeium/windsurf/mcp_config.json"),
            Client::Antigravity => {
                // Current releases read ~/.gemini/config/; the first ones read ~/.gemini/antigravity/.
                let new = home.join(".gemini/config/mcp_config.json");
                let old = home.join(".gemini/antigravity/mcp_config.json");
                if !new.exists() && old.exists() { old } else { new }
            }
            Client::Vscode => {
                // The user profile's mcp.json ("MCP: Open User Configuration").
                let user = if cfg!(windows) {
                    env::var_os("APPDATA").filter(|v| !v.is_empty()).map(PathBuf::from).ok_or("APPDATA is not set")?
                } else if cfg!(target_os = "macos") {
                    home.join("Library/Application Support")
                } else {
                    config.unwrap_or_else(|| home.join(".config"))
                };
                user.join("Code/User/mcp.json")
            }
        })
    }

    fn key(self) -> &'static str {
        match self {
            Client::Opencode => "mcp",
            Client::Vscode => "servers",
            _ => "mcpServers",
        }
    }
}

/// A stdio server as servers.json describes it.
struct Found {
    command: String,
    args: Vec<Value>,
    env: Map<String, Value>,
    cwd: Option<Value>,
}

impl Found {
    fn spec(&self) -> Value {
        let mut spec = Map::new();
        spec.insert("command".into(), json!(self.command));
        spec.insert("args".into(), Value::Array(self.args.clone()));
        if !self.env.is_empty() {
            spec.insert("env".into(), Value::Object(self.env.clone()));
        }
        if let Some(cwd) = &self.cwd {
            spec.insert("cwd".into(), cwd.clone());
        }
        Value::Object(spec)
    }
}

/// Gemini CLI expands `$VAR` as well as `${VAR}`; mcp-lazy only knows the braces.
fn braces(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'$' && i + 1 < b.len() && (b[i + 1].is_ascii_alphabetic() || b[i + 1] == b'_') {
            let start = i + 1;
            let mut j = start;
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                j += 1;
            }
            out.push_str("${");
            out.push_str(&s[start..j]);
            out.push('}');
            i = j;
        } else {
            let ch = s[i..].chars().next().unwrap_or_default();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// opencode's `{env:NAME}` becomes `${NAME}`. opencode takes `${` literally, which mcp-lazy
/// would expand, so it is escaped (`$${`). `{file:path}` means the same in both.
fn opencode_vars(s: &str) -> String {
    let s = s.replace("${", "$${");
    let mut out = String::with_capacity(s.len());
    let mut rest = s.as_str();
    while let Some(i) = rest.find("{env:") {
        let after = &rest[i + 5..];
        match after.split_once('}') {
            Some((name, tail)) if is_var_name(name) => {
                out.push_str(&rest[..i]);
                out.push_str("${");
                out.push_str(name);
                out.push('}');
                rest = tail;
            }
            _ => {
                out.push_str(&rest[..i + 5]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn is_var_name(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') && !s.as_bytes()[0].is_ascii_digit()
}

/// `${env:NAME}` (Cursor, VS Code, Windsurf) becomes mcp-lazy's `${NAME}`.
fn env_braces(s: &str) -> String {
    s.replace("${env:", "${")
}

/// The first `${...}` in an editor's entry that only the editor can fill in
/// (`${input:x}`, `${workspaceFolder}`, `${userHome}`, ...), if any.
fn editor_only_variable(s: &str) -> Option<String> {
    let mut rest = s;
    while let Some(i) = rest.find("${") {
        let after = &rest[i + 2..];
        let end = after.find('}').unwrap_or(after.len());
        let inner = &after[..end];
        if !inner.starts_with("env:") || inner.len() == 4 {
            return Some(format!("${{{inner}}}"));
        }
        rest = &after[end..];
    }
    None
}

fn strings(v: Option<&Value>, fix: &dyn Fn(&str) -> String) -> Vec<Value> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().map(|x| x.as_str().map(|s| json!(fix(s))).unwrap_or_else(|| x.clone())).collect())
        .unwrap_or_default()
}

fn env_map(v: Option<&Value>, fix: &dyn Fn(&str) -> String) -> Map<String, Value> {
    v.and_then(Value::as_object)
        .map(|o| {
            o.iter().map(|(k, x)| (k.clone(), x.as_str().map(|s| json!(fix(s))).unwrap_or_else(|| x.clone()))).collect()
        })
        .unwrap_or_default()
}

/// The stdio server an entry starts, or why it is skipped.
fn read_entry(client: Client, entry: &Value) -> Result<Found, String> {
    let obj = entry.as_object().ok_or("not an object")?;
    let same = |s: &str| s.to_string();
    match client {
        Client::Claude => {
            let kind = obj.get("type").and_then(Value::as_str).unwrap_or("stdio");
            let command = obj.get("command").and_then(Value::as_str).filter(|_| kind == "stdio");
            let command = command.ok_or_else(|| format!("not a stdio server ({kind})"))?;
            Ok(Found {
                command: command.into(),
                args: strings(obj.get("args"), &same),
                env: env_map(obj.get("env"), &same),
                cwd: None,
            })
        }
        Client::Gemini => {
            if obj.contains_key("url") || obj.contains_key("httpUrl") {
                return Err("a remote server".into());
            }
            let command = obj.get("command").and_then(Value::as_str).ok_or("no `command`")?;
            Ok(Found {
                command: braces(command),
                args: strings(obj.get("args"), &braces),
                env: env_map(obj.get("env"), &braces),
                cwd: obj.get("cwd").filter(|c| c.is_string()).map(|c| json!(braces(c.as_str().unwrap_or("")))),
            })
        }
        Client::Opencode => {
            let kind = obj.get("type").and_then(Value::as_str).unwrap_or("local");
            if kind != "local" {
                return Err(format!("not a local server ({kind})"));
            }
            let cmd = obj.get("command").and_then(Value::as_array).ok_or("no `command` list")?;
            let (first, rest) = cmd.split_first().ok_or("empty `command`")?;
            let command = first.as_str().ok_or("`command` must hold strings")?;
            let env = obj.get("environment").or_else(|| obj.get("env"));
            let texts = cmd.iter().chain(env.and_then(Value::as_object).into_iter().flat_map(Map::values));
            if texts.filter_map(Value::as_str).any(|t| t.contains("${env:")) {
                return Err("has `${env:...}`, which opencode reads as a `$` before the variable; mcp-lazy cannot \
                            express that"
                    .into());
            }
            let args = rest.iter().map(|x| x.as_str().map(|s| json!(opencode_vars(s))).unwrap_or_else(|| x.clone()));
            Ok(Found {
                command: opencode_vars(command),
                args: args.collect(),
                env: env_map(env, &opencode_vars),
                cwd: None,
            })
        }
        Client::Cursor | Client::Vscode | Client::Antigravity | Client::Windsurf => {
            let kind = obj.get("type").and_then(Value::as_str).unwrap_or("stdio");
            if kind != "stdio" || ["url", "serverUrl", "httpUrl"].iter().any(|k| obj.contains_key(*k)) {
                return Err("a remote server".into());
            }
            if obj.contains_key("envFile") {
                return Err("uses `envFile`, which mcp-lazy does not read; move those variables to `env`".into());
            }
            let command = obj.get("command").and_then(Value::as_str).ok_or("no `command`")?;
            let mut texts: Vec<&str> = vec![command];
            for k in ["args", "cwd"] {
                match obj.get(k) {
                    Some(Value::Array(a)) => texts.extend(a.iter().filter_map(Value::as_str)),
                    Some(Value::String(s)) => texts.push(s),
                    _ => {}
                }
            }
            texts.extend(
                obj.get("env").and_then(Value::as_object).into_iter().flatten().filter_map(|(_, v)| v.as_str()),
            );
            if let Some(var) = texts.iter().find_map(|t| editor_only_variable(t)) {
                return Err(format!("uses {var}, which only the editor can fill in"));
            }
            Ok(Found {
                command: env_braces(command),
                args: strings(obj.get("args"), &env_braces),
                env: env_map(obj.get("env"), &env_braces),
                cwd: obj.get("cwd").and_then(Value::as_str).map(|c| json!(env_braces(c))),
            })
        }
    }
}

/// Point a client entry at `mcp-lazy connect NAME`, keeping the client's own settings.
fn rewrite(client: Client, entry: &mut Value, exe: &str, name: &str) {
    match client {
        Client::Claude => *entry = json!({"type": "stdio", "command": exe, "args": ["connect", name], "env": {}}),
        Client::Gemini | Client::Cursor | Client::Vscode | Client::Antigravity | Client::Windsurf => {
            if let Some(o) = entry.as_object_mut() {
                o.insert("command".into(), json!(exe));
                o.insert("args".into(), json!(["connect", name]));
                o.remove("env");
                o.remove("cwd");
            }
        }
        Client::Opencode => {
            if let Some(o) = entry.as_object_mut() {
                o.insert("command".into(), json!([exe, "connect", name]));
                o.remove("environment");
                o.remove("env");
            }
        }
    }
}

fn is_mcp_lazy(entry: &Value, client: Client, exe: &str) -> bool {
    let cmd = match client {
        Client::Opencode => entry.pointer("/command/0").and_then(Value::as_str),
        _ => entry.get("command").and_then(Value::as_str),
    };
    cmd.is_some_and(|c| c == exe || Path::new(c).file_stem().is_some_and(|f| f == "mcp-lazy"))
}

fn is_disabled(entry: &Value) -> bool {
    entry.get("disabled") == Some(&Value::Bool(true)) || entry.get("enabled") == Some(&Value::Bool(false))
}

/// What the client's enabled `mcp-lazy hub` entries serve.
fn hubs(entries: &Map<String, Value>, client: Client, exe: &str) -> Vec<Selection> {
    let words = |v: Option<&Value>| -> Option<Vec<String>> {
        v?.as_array()?.iter().map(|w| w.as_str().map(String::from)).collect()
    };
    entries
        .values()
        .filter(|e| is_mcp_lazy(e, client, exe) && !is_disabled(e))
        .filter_map(|e| {
            let args = match client {
                Client::Opencode => words(e.get("command"))?.split_off(1),
                _ => words(e.get("args"))?,
            };
            let (first, rest) = args.split_first()?;
            if first == "hub" { Selection::from_args(rest).ok() } else { None }
        })
        .collect()
}

fn read_json(path: &Path) -> Result<Value, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| {
        let hint = if text.contains("//") || text.contains("/*") || e.to_string().contains("trailing comma") {
            "\n  It looks like JSON with comments or trailing commas, which mcp-lazy cannot rewrite without \
             losing them.\n  Remove them, or point the entries at mcp-lazy by hand (see the README)."
        } else {
            ""
        };
        format!("{}: {e}{hint}", path.display())
    })
}

/// mcp-lazy's own file (servers.json, settings.json, a backup): always 0600 on Unix,
/// in a 0700 directory when mcp-lazy has to create it.
pub fn write_json(path: &Path, v: &Value) -> Result<(), String> {
    write_atomic(path, json_text(v)?.as_bytes(), true)
}

/// A client's config: it keeps the permissions it had (~/.claude.json is 0600).
fn write_client_json(path: &Path, v: &Value) -> Result<(), String> {
    write_atomic(path, json_text(v)?.as_bytes(), false)
}

fn json_text(v: &Value) -> Result<String, String> {
    let mut text = serde_json::to_string_pretty(v).map_err(|e| e.to_string())?;
    text.push('\n');
    Ok(text)
}

/// Where a write must land: the file a symbolic link points to (dotfiles managed with
/// stow or chezmoi), so that renaming over it does not replace the link. A link that
/// leads nowhere is an error: writing would create a file somewhere unexpected.
fn resolve(path: &Path) -> Result<PathBuf, String> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => fs::canonicalize(path).map_err(|e| {
            format!("{}: a symbolic link that does not lead to a file ({e}); fix or remove the link", path.display())
        }),
        _ => Ok(path.to_path_buf()),
    }
}

/// Copy a file as one of mcp-lazy's own (0600), whatever mode the original has.
fn backup_file(from: &Path, to: &Path) -> Result<(), String> {
    let bytes = fs::read(from).map_err(|e| format!("{}: {e}", from.display()))?;
    write_atomic(to, &bytes, true)
}

/// Create a missing directory 0700 (its own parents get the default mode).
fn create_private_dir(dir: &Path) -> Result<(), String> {
    if dir.as_os_str().is_empty() || dir.exists() {
        return Ok(());
    }
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    #[cfg(unix)]
    let created = std::os::unix::fs::DirBuilderExt::mode(&mut fs::DirBuilder::new(), 0o700).create(dir);
    #[cfg(not(unix))]
    let created = fs::create_dir(dir);
    match created {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(format!("{}: {e}", dir.display())),
        _ => Ok(()),
    }
}

/// The temporary file next to `path`, created 0600 from the start so that no
/// secret is ever readable by others, even for a moment.
fn create_temp(path: &Path) -> Result<(fs::File, PathBuf), String> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let mut attempts = 0;
    loop {
        let tmp = path.with_extension(format!("tmp{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let mut open = fs::OpenOptions::new();
        open.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
        match open.open(&tmp) {
            Ok(f) => return Ok((f, tmp)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempts < 3 => attempts += 1,
            Err(e) => return Err(format!("{}: {e}", tmp.display())),
        }
    }
}

/// Write a temporary file and rename it over `path`, so readers never see half a file.
/// `private` files end up 0600; the others keep the permissions of the file they replace.
fn write_atomic(path: &Path, bytes: &[u8], private: bool) -> Result<(), String> {
    let path = &resolve(path)?;
    if let Some(dir) = path.parent() {
        if private {
            create_private_dir(dir)?;
        } else {
            fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
    }
    let (mut file, tmp) = create_temp(path)?;
    let done = (|| {
        file.write_all(bytes).map_err(|e| format!("{}: {e}", tmp.display()))?;
        if !private && let Ok(m) = fs::metadata(path) {
            let _ = file.set_permissions(m.permissions());
        }
        // The creation mode is cut by the umask; a private file is exactly 0600.
        #[cfg(unix)]
        if private {
            file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))
                .map_err(|e| format!("{}: {e}", tmp.display()))?;
        }
        drop(file);
        fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
    })();
    if done.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    done
}

/// When a file last changed, and its size: enough to notice that someone rewrote it.
pub fn stamp(path: &Path) -> Option<(std::time::SystemTime, u64)> {
    fs::metadata(path).ok().and_then(|m| Some((m.modified().ok()?, m.len())))
}

pub struct Options {
    pub write: bool,
    pub only: Option<Vec<String>>,
    pub except: Vec<String>,
    pub file: Option<PathBuf>,
    /// Daemon mode: no output, one rolling backup instead of a timestamped one.
    pub quiet: bool,
}

pub struct Report {
    pub moved: Vec<String>,
    pub backup: Option<PathBuf>,
}

/// Import one client's servers. Retries when the client rewrites its file meanwhile.
pub fn import(client: Client, opts: &Options) -> Result<Report, String> {
    let path = match &opts.file {
        Some(f) => f.clone(),
        None => client.default_path()?,
    };
    for _attempt in 0..3 {
        match import_once(client, opts, &path)? {
            Some(report) => return Ok(report),
            None => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }
    Err(format!("{} kept changing while mcp-lazy tried to update it; try again", path.display()))
}

fn import_once(client: Client, opts: &Options, path: &Path) -> Result<Option<Report>, String> {
    let say = |s: String| {
        if !opts.quiet {
            println!("{s}");
        }
    };
    let paths = Paths::new()?;
    let exe = env::current_exe().map_err(|e| e.to_string())?.to_string_lossy().to_string();
    // Fail on a link that leads nowhere before anything is written, backup included.
    resolve(path)?;
    resolve(&paths.config)?;
    let before = stamp(path).ok_or_else(|| format!("{} not found", path.display()))?;
    let mut doc = read_json(path)?;
    let mut servers = if paths.config.exists() { read_json(&paths.config)? } else { json!({}) };
    let servers_obj = servers.as_object_mut().ok_or("servers.json must hold an object")?;
    let Some(entries) = doc.get_mut(client.key()).and_then(Value::as_object_mut) else {
        say(format!("No `{}` in {}.", client.key(), path.display()));
        return Ok(Some(Report { moved: Vec::new(), backup: None }));
    };

    say(format!("{} ({}):", client.label(), path.display()));
    // Servers a hub entry already offers get no `connect` entry of their own:
    // the client would list their tools twice.
    let hubs = hubs(entries, client, &exe);
    let mut moved = Vec::new();
    let mut served = Vec::new();
    for (name, entry) in entries.iter_mut() {
        if opts.only.as_ref().is_some_and(|o| !o.contains(name)) || opts.except.contains(name) {
            continue;
        }
        let skip = |why: &str| say(format!("  skip  {name}: {why}"));
        if is_mcp_lazy(entry, client, &exe) {
            skip("already uses mcp-lazy");
            continue;
        }
        if is_disabled(entry) {
            skip("disabled in the client");
            continue;
        }
        let found = match read_entry(client, entry) {
            Ok(f) => f,
            Err(why) => {
                skip(&why);
                continue;
            }
        };
        if !valid_name(name) {
            skip("name must be letters, digits, '-', '_' or '.'");
            continue;
        }
        let spec = found.spec();
        let by_hub = hubs.iter().any(|h| h.wants(name));
        let note = if by_hub { " (served by hub)" } else { "" };
        match servers_obj.get(name) {
            Some(existing) if *existing != spec => {
                skip("a different server with this name is already in servers.json");
                continue;
            }
            Some(_) => say(format!("  link  {name}: already in servers.json{note}")),
            None => {
                servers_obj.insert(name.clone(), spec);
                say(format!("  move  {name}: {}{note}", found.command));
            }
        }
        if by_hub {
            served.push(name.clone());
        } else {
            rewrite(client, entry, &exe, name);
        }
        moved.push(name.clone());
    }
    for name in &served {
        entries.shift_remove(name);
    }

    if moved.is_empty() {
        say("Nothing to import.".into());
        return Ok(Some(Report { moved, backup: None }));
    }
    if !opts.write {
        say(format!("\nDry run: run again with --write to apply ({}).", servers_word(moved.len())));
        return Ok(Some(Report { moved, backup: None }));
    }
    // The client may have rewritten its file while we worked: then start over.
    if stamp(path) != Some(before) {
        return Ok(None);
    }
    let backup = if opts.quiet {
        path.with_extension("json.bak-mcp-lazy-auto")
    } else {
        path.with_extension(format!("json.bak-mcp-lazy-{}", now_utc().replace([' ', ':'], "-")))
    };
    backup_file(path, &backup).map_err(|e| format!("backup {}: {e}", backup.display()))?;
    write_json(&paths.config, &servers)?;
    if stamp(path) != Some(before) {
        return Ok(None);
    }
    write_client_json(path, &doc)?;
    say(format!(
        "\nMoved {} to {}.\nBackup of the old file: {}\nRestart your {} sessions to use them.",
        servers_word(moved.len()),
        paths.config.display(),
        backup.display(),
        client.label()
    ));
    Ok(Some(Report { moved, backup: Some(backup) }))
}

fn servers_word(n: usize) -> String {
    if n == 1 { "1 server".into() } else { format!("{n} servers") }
}

fn list(arg: &str) -> Vec<String> {
    arg.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()
}

pub fn run(args: &[String]) -> Result<(), String> {
    let usage = "usage: mcp-lazy import claude|gemini|opencode|cursor|vscode|antigravity|windsurf \
                 [--write] [--only a,b] [--except a,b] [--file PATH]";
    let client = args.first().and_then(|c| Client::parse(c)).ok_or(usage)?;
    let mut opts = Options { write: false, only: None, except: Vec::new(), file: None, quiet: false };
    let mut it = args[1..].iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--write" => opts.write = true,
            "--only" => opts.only = Some(list(&need_value("--only", it.next(), usage)?)),
            "--except" => opts.except = list(&need_value("--except", it.next(), usage)?),
            "--file" => opts.file = Some(PathBuf::from(need_value("--file", it.next(), usage)?)),
            other => return Err(format!("unknown option {other}; {usage}")),
        }
    }
    import(client, &opts).map(|_| ())
}

/// `$XDG_CONFIG_HOME/mcp-lazy/settings.json`: `{"auto_import": ["claude"], "auto_import_except": ["x"]}`.
pub struct Settings {
    pub auto_import: Vec<Client>,
    pub except: Vec<String>,
}

pub fn settings_path(paths: &Paths) -> PathBuf {
    paths.config.with_file_name("settings.json")
}

pub fn load_settings(paths: &Paths) -> Settings {
    let v = read_json(&settings_path(paths)).unwrap_or(Value::Null);
    let names = |k: &str| -> Vec<String> {
        v.get(k).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(String::from).collect()
    };
    Settings {
        auto_import: names("auto_import").iter().filter_map(|c| Client::parse(c)).collect(),
        except: names("auto_import_except"),
    }
}

const AUTO_USAGE: &str = "usage: mcp-lazy auto-import off | CLIENT... [--except a,b]";

/// `mcp-lazy auto-import [off | CLIENT... [--except a,b]]`: show, set or clear,
/// and import right away for the clients turned on.
pub fn auto_import_cmd(args: &[String]) -> Result<(), String> {
    let paths = Paths::new()?;
    let path = settings_path(&paths);
    let mut doc = read_json(&path).unwrap_or_else(|_| json!({}));
    if !doc.is_object() {
        doc = json!({});
    }
    if args.is_empty() {
        let s = load_settings(&paths);
        if s.auto_import.is_empty() {
            println!("Auto-import is off. Turn it on with: mcp-lazy auto-import claude [cursor vscode ...]");
        } else {
            let names: Vec<&str> = s.auto_import.iter().map(|c| c.name()).collect();
            println!("Auto-import is on for: {}", names.join(", "));
            if !s.except.is_empty() {
                println!("Never imported: {}", s.except.join(", "));
            }
        }
        return Ok(());
    }
    if args == ["off"] {
        doc["auto_import"] = json!([]);
        write_json(&path, &doc)?;
        println!("Auto-import is off ({}).", path.display());
        return Ok(());
    }
    let mut clients = Vec::new();
    let mut except: Option<Vec<String>> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--except" {
            except = Some(list(&need_value("--except", it.next(), AUTO_USAGE)?));
            continue;
        }
        let c = Client::parse(a).ok_or_else(|| format!("unknown client {a:?}: use {CLIENT_NAMES}"))?;
        if !clients.contains(&c) {
            clients.push(c);
        }
    }
    doc["auto_import"] = json!(clients.iter().map(|c| c.name()).collect::<Vec<_>>());
    if let Some(e) = &except {
        doc["auto_import_except"] = json!(e);
    }
    write_json(&path, &doc)?;
    println!(
        "Auto-import is on for: {} ({}).",
        clients.iter().map(|c| c.name()).collect::<Vec<_>>().join(", "),
        path.display()
    );
    println!("While the daemon runs, new stdio servers in these clients are moved to mcp-lazy within seconds.\n");
    let except = load_settings(&paths).except;
    for c in clients {
        let opts = Options { write: true, only: None, except: except.clone(), file: None, quiet: false };
        match import(c, &opts) {
            Ok(_) => {}
            Err(e) if e.ends_with("not found") => println!("{}: no config file yet; it will be watched", c.label()),
            Err(e) => println!("{}: {e}", c.label()),
        }
        println!();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemini_dollar_variables_get_braces() {
        assert_eq!(braces("$TOKEN"), "${TOKEN}");
        assert_eq!(braces("Bearer $A_B and ${C}"), "Bearer ${A_B} and ${C}");
        assert_eq!(braces("cost $5 or $"), "cost $5 or $");
        assert_eq!(braces("ñ$X"), "ñ${X}");
    }

    #[test]
    fn opencode_env_references_get_braces() {
        assert_eq!(opencode_vars("{env:GH_TOKEN}"), "${GH_TOKEN}");
        assert_eq!(opencode_vars("Bearer {env:A}/{env:B_2}"), "Bearer ${A}/${B_2}");
        assert_eq!(opencode_vars("{file:~/.secret} and {{env:A}"), "{file:~/.secret} and {${A}");
        assert_eq!(opencode_vars("plain"), "plain");
        // Not a variable name: left as written.
        assert_eq!(opencode_vars("{env:} {env:1A} {env:A B} {env:A"), "{env:} {env:1A} {env:A B} {env:A");
        // opencode keeps `${` literally; mcp-lazy would expand it.
        assert_eq!(opencode_vars("${HOME} x"), "$${HOME} x");
        assert_eq!(opencode_vars("$${X}"), "$$${X}");

        let ok = read_entry(
            Client::Opencode,
            &json!({"command": ["s", "{env:T}", "--n", 3, "${LIT}"], "environment": {"K": "{env:T}", "N": 1}}),
        )
        .unwrap();
        assert_eq!(ok.args, [json!("${T}"), json!("--n"), json!(3), json!("$${LIT}")]);
        assert_eq!((ok.env["K"].clone(), ok.env["N"].clone()), (json!("${T}"), json!(1)));
        let ok = read_entry(Client::Opencode, &json!({"command": ["{env:BIN}"], "env": {"K": "{env:T}"}})).unwrap();
        assert_eq!((ok.command.as_str(), ok.env["K"].clone()), ("${BIN}", json!("${T}")));
        // `$` right before `{env:`: no way to say that in mcp-lazy's syntax, so the entry is skipped.
        for entry in
            [json!({"command": ["s", "${env:T}"]}), json!({"command": ["s"], "environment": {"K": "a${env:T}"}})]
        {
            assert!(read_entry(Client::Opencode, &entry).err().unwrap().contains("${env:"), "{entry}");
        }
    }

    #[test]
    fn entries_per_client() {
        let c = read_entry(Client::Claude, &json!({"command": "npx", "args": ["-y", "s"], "env": {"K": "v"}})).unwrap();
        assert_eq!((c.command.as_str(), c.args.len(), c.env.len()), ("npx", 2, 1));
        assert!(read_entry(Client::Claude, &json!({"type": "http", "url": "https://x"})).is_err());

        let g = read_entry(Client::Gemini, &json!({"command": "srv", "env": {"K": "$TOKEN"}, "trust": true})).unwrap();
        assert_eq!(g.env["K"], "${TOKEN}");
        assert!(read_entry(Client::Gemini, &json!({"httpUrl": "https://x"})).is_err());

        let o = read_entry(
            Client::Opencode,
            &json!({"type": "local", "command": ["npx", "-y", "s"], "environment": {"K": "v"}}),
        )
        .unwrap();
        assert_eq!((o.command.as_str(), o.args.len(), o.env.len()), ("npx", 2, 1));
        assert!(read_entry(Client::Opencode, &json!({"type": "remote", "url": "https://x"})).is_err());
    }

    #[test]
    fn rewrites_keep_client_settings() {
        let mut g = json!({"command": "srv", "args": [], "env": {"K": "v"}, "trust": true, "timeout": 5000});
        rewrite(Client::Gemini, &mut g, "/bin/mcp-lazy", "srv");
        assert_eq!(g, json!({"command": "/bin/mcp-lazy", "args": ["connect", "srv"], "trust": true, "timeout": 5000}));
        let mut o = json!({"type": "local", "command": ["npx"], "environment": {}, "enabled": true});
        rewrite(Client::Opencode, &mut o, "/bin/mcp-lazy", "x");
        assert_eq!(o, json!({"type": "local", "command": ["/bin/mcp-lazy", "connect", "x"], "enabled": true}));
        assert!(is_mcp_lazy(&o, Client::Opencode, "/other/path"));
    }

    #[test]
    fn editor_entries() {
        let v = read_entry(
            Client::Vscode,
            &json!({"type": "stdio", "command": "npx", "args": ["-y", "s"], "env": {"T": "${env:GH_TOKEN}"}}),
        )
        .unwrap();
        assert_eq!(v.env["T"], "${GH_TOKEN}");
        assert!(read_entry(Client::Vscode, &json!({"type": "http", "url": "https://x"})).is_err());
        let e = read_entry(Client::Vscode, &json!({"type": "stdio", "command": "s", "env": {"K": "${input:key}"}}));
        assert!(e.err().unwrap().contains("${input:key}"));
        assert!(read_entry(Client::Cursor, &json!({"command": "s", "args": ["${workspaceFolder}"]})).is_err());
        assert!(read_entry(Client::Cursor, &json!({"command": "s", "envFile": ".env"})).is_err());
        assert!(read_entry(Client::Windsurf, &json!({"serverUrl": "https://x"})).is_err());
        let a = read_entry(Client::Antigravity, &json!({"command": "s", "cwd": "/w", "disabledTools": []})).unwrap();
        assert_eq!(a.cwd, Some(json!("/w")));

        let mut w = json!({"command": "s", "args": [], "env": {"K": "v"}, "disabled": false, "disabledTools": ["x"]});
        rewrite(Client::Windsurf, &mut w, "/bin/mcp-lazy", "s");
        assert_eq!(
            w,
            json!({"command": "/bin/mcp-lazy", "args": ["connect", "s"], "disabled": false, "disabledTools": ["x"]})
        );
        let mut v = json!({"type": "stdio", "command": "s", "cwd": "/w"});
        rewrite(Client::Vscode, &mut v, "/bin/mcp-lazy", "s");
        assert_eq!(v, json!({"type": "stdio", "command": "/bin/mcp-lazy", "args": ["connect", "s"]}));
        assert_eq!(editor_only_variable("${env:A} and ${userHome}/x"), Some("${userHome}".into()));
        assert_eq!(editor_only_variable("plain ${env:A}"), None);
    }

    #[test]
    fn hub_entries_per_client() {
        let exe = "/bin/mcp-lazy";
        let wants = |client, entries: Value, name| {
            hubs(entries.as_object().unwrap(), client, exe).iter().any(|h| h.wants(name))
        };
        for c in [Client::Claude, Client::Gemini, Client::Cursor, Client::Vscode, Client::Antigravity, Client::Windsurf]
        {
            assert!(wants(c, json!({"hub": {"command": exe, "args": ["hub"]}, "s": {"command": "npx"}}), "s"), "{c:?}");
            assert!(!wants(c, json!({"s": {"command": "npx"}}), "s"), "{c:?}: no hub");
            assert!(!wants(c, json!({"x": {"command": exe, "args": ["connect", "x"]}}), "s"), "{c:?}: connect");
        }
        let oc = json!({"h": {"type": "local", "command": ["/elsewhere/mcp-lazy", "hub"], "enabled": true}});
        assert!(wants(Client::Opencode, oc, "s"));
        let off = json!({"h": {"type": "local", "command": [exe, "hub"], "enabled": false}});
        assert!(!wants(Client::Opencode, off, "s"), "a disabled hub serves nothing");
        let off = json!({"h": {"command": exe, "args": ["hub"], "disabled": true}});
        assert!(!wants(Client::Windsurf, off, "s"));

        let only = json!({"h": {"command": exe, "args": ["hub", "--only", "a,b"]}});
        assert!(wants(Client::Claude, only.clone(), "a") && !wants(Client::Claude, only, "s"));
        let except = json!({"h": {"command": exe, "args": ["hub", "--except=s"]}});
        assert!(wants(Client::Claude, except.clone(), "a") && !wants(Client::Claude, except, "s"));
        // Two hubs: a server either of them offers is served.
        let two = json!({
            "h1": {"command": exe, "args": ["hub", "--only", "a"]},
            "h2": {"command": exe, "args": ["hub", "--only", "b"]}
        });
        assert!(wants(Client::Claude, two.clone(), "b") && !wants(Client::Claude, two, "s"));
    }

    #[test]
    fn options_without_a_value_are_usage_errors() {
        let run_with = |args: &[&str]| run(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>()).err().unwrap();
        assert!(run_with(&["claude", "--only"]).starts_with("--only needs a value; usage: mcp-lazy import"));
        assert!(run_with(&["claude", "--only", "--write"]).starts_with("--only needs a value"));
        assert!(run_with(&["claude", "--only", ""]).starts_with("--only needs a value"));
        assert!(run_with(&["claude", "--except", "--file", "x"]).starts_with("--except needs a value"));
        assert!(run_with(&["claude", "--file"]).starts_with("--file needs a value"));
        assert!(run_with(&["claude", "--write", "--file", "--only", "a"]).starts_with("--file needs a value"));
    }
}
