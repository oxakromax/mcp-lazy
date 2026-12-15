//! mcp-lazy: start stdio MCP servers only when a tool is actually called.

mod args;
mod cache;
mod cli;
mod connect;
mod daemon;
mod hub;
mod import;
mod lifetime;
mod log;
mod paths;
mod proc;
mod server;
mod sha256;
mod shared;
mod transport;
mod update;

use std::env;
use std::process::ExitCode;

const USAGE: &str = "\
mcp-lazy — start stdio MCP servers only when a tool is actually called

USAGE:
  mcp-lazy connect <name>     what your MCP client runs instead of the server
  mcp-lazy run [--idle-timeout SECS] [--] COMMAND [ARGS...]
                              the same for a server given right there, without
                              servers.json (uses the client's env and directory)
  mcp-lazy hub [--only a,b] [--except a,b] [--search]
                              one MCP entry for all servers, tools named
                              <server>__<tool>; picks up added servers;
                              --search offers only list_tools, search_tools
                              and call_tool
  mcp-lazy import CLIENT [--write] [--only a,b] [--except a,b] [--file PATH]
                              move a client's stdio servers to mcp-lazy
                              (shows what it would do unless --write); CLIENT:
                              claude gemini opencode cursor vscode antigravity
                              windsurf
  mcp-lazy auto-import [off | CLIENT... [--except a,b]]
                              keep moving servers added to those clients later
  mcp-lazy update             install the newest release
        [--check] [--version vX.Y.Z] [--force]
  mcp-lazy status [--json]    which servers are running, their memory and idle time
  mcp-lazy keep NAME DURATION keep NAME running at least that long (90m, 2h; off)
  mcp-lazy stop NAME          stop NAME now in every session (unsaved state is lost)
  mcp-lazy warmup [--force] [NAME...]
                              fill the cache now, so first sessions start faster
  mcp-lazy daemon             the shared daemon (started by `connect` when needed)
  mcp-lazy --version

Servers are defined in servers.json: $XDG_CONFIG_HOME/mcp-lazy/ (Linux, macOS;
usually ~/.config/mcp-lazy/) or %APPDATA%\\mcp-lazy\\ (Windows):
  { \"name\": { \"command\": \"...\", \"args\": [], \"env\": {}, \"cwd\": null,
               \"key_files\": [], \"idle_timeout\": 1800, \"lifetime_tool\": true,
               \"shared\": false, \"capture_stderr\": true } }
Strings may use ${VAR} (environment) and {file:PATH} (a file's contents).
";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if let Some("connect" | "run" | "hub" | "daemon") = args.first().map(String::as_str) {
        // First thing, before anything is started: see `proc::handle_hygiene`.
        proc::handle_hygiene();
    }
    let result = match args.first().map(String::as_str) {
        Some("connect") if args.len() == 2 => connect::run(&args[1]),
        Some("run") => connect::run_adhoc(&args[1..]),
        Some("hub") => hub::run(&args[1..]),
        Some("status") => cli::status(&args[1..]),
        Some("warmup") => cli::warmup(&args[1..]),
        Some(cmd @ ("keep" | "stop")) => cli::lifetime(cmd, &args[1..]),
        Some("daemon") if args.len() == 1 => {
            update::cleanup_old();
            daemon::run()
        }
        Some("update") => update::run(&args[1..]),
        Some("import") => import::run(&args[1..]),
        Some("auto-import") => import::auto_import_cmd(&args[1..]),
        Some("--version" | "-V") => {
            println!("mcp-lazy {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("--help" | "-h" | "help") => {
            print!("{USAGE}");
            Ok(())
        }
        _ => {
            eprint!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = std::io::Write::write_fmt(&mut std::io::stderr(), format_args!("mcp-lazy: {e}\n"));
            ExitCode::FAILURE
        }
    }
}
