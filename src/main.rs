//! mcp-lazy: start stdio MCP servers only when a tool is actually called.

mod cache;
mod cli;
mod connect;
mod daemon;
mod hub;
mod import;
mod log;
mod paths;
mod proc;
mod server;
mod sha256;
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
  mcp-lazy hub [--only a,b] [--except a,b]
                              one MCP entry for all servers, tools named
                              <server>__<tool>; picks up added servers
  mcp-lazy import claude      move Claude Code's stdio servers to mcp-lazy
        [--write] [--only a,b] [--except a,b] [--file PATH]
                              (shows what it would do unless --write)
  mcp-lazy update             install the newest release
        [--check] [--version vX.Y.Z] [--force]
  mcp-lazy status [--json]    which servers are running, their memory and idle time
  mcp-lazy warmup [--force] [NAME...]
                              fill the cache now, so first sessions start faster
  mcp-lazy daemon             the shared daemon (started by `connect` when needed)
  mcp-lazy --version

Servers are defined in servers.json: $XDG_CONFIG_HOME/mcp-lazy/ (Linux, macOS;
usually ~/.config/mcp-lazy/) or %APPDATA%\\mcp-lazy\\ (Windows):
  { \"name\": { \"command\": \"...\", \"args\": [], \"env\": {}, \"cwd\": null,
               \"key_files\": [], \"idle_timeout\": 1800 } }
Strings may use ${VAR} (environment) and {file:PATH} (a file's contents).
";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("connect") if args.len() == 2 => connect::run(&args[1]),
        Some("run") => connect::run_adhoc(&args[1..]),
        Some("hub") => hub::run(&args[1..]),
        Some("status") => cli::status(&args[1..]),
        Some("warmup") => cli::warmup(&args[1..]),
        Some("daemon") if args.len() == 1 => {
            update::cleanup_old();
            daemon::run()
        }
        Some("update") => update::run(&args[1..]),
        Some("import") => import::run(&args[1..]),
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
            eprintln!("mcp-lazy: {e}");
            ExitCode::FAILURE
        }
    }
}
