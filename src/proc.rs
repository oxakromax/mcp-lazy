//! Platform details of starting processes: process groups, the detached daemon,
//! and finding a command on `PATH`.

use std::env;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

#[cfg(windows)]
mod win {
    pub const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    pub const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
}

/// Put a real server in its own process group, so a signal (or Ctrl+C) meant
/// for the daemon or the client does not reach it.
pub fn own_process_group(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // No console window pops up for console servers started by the daemon.
        cmd.creation_flags(win::CREATE_NEW_PROCESS_GROUP | win::CREATE_NO_WINDOW);
    }
}

/// Start the daemon so that it outlives the client that started it.
pub fn spawn_detached(cmd: &mut Command) -> std::io::Result<Child> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
        cmd.spawn()
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // A hidden console of its own (servers it starts inherit it instead of
        // opening windows), its own process group, and out of the client's job
        // object: Node-based clients put their children in a job that is killed
        // when the client exits.
        let base = win::CREATE_NEW_PROCESS_GROUP | win::CREATE_NO_WINDOW;
        cmd.creation_flags(base | win::CREATE_BREAKAWAY_FROM_JOB);
        match cmd.spawn() {
            Ok(c) => Ok(c),
            // The job does not allow breaking away: start it inside the job.
            Err(_) => {
                cmd.creation_flags(base);
                cmd.spawn()
            }
        }
    }
}

fn has_separator(cmd: &str) -> bool {
    cmd.contains('/') || (cfg!(windows) && (cmd.contains('\\') || cmd.contains(':')))
}

/// The file `cmd` runs, the way the OS looks it up. On Windows this also finds
/// `npx.cmd`, `uvx.exe`, ... from a bare `npx`, following `PATHEXT`.
pub fn resolve_command(cmd: &str) -> Option<PathBuf> {
    resolve_in(cmd, &env::var_os("PATH")?)
}

/// `resolve_command` with the given `PATH`.
pub fn resolve_in(cmd: &str, path: &std::ffi::OsStr) -> Option<PathBuf> {
    if has_separator(cmd) {
        return Some(PathBuf::from(cmd));
    }
    let dirs: Vec<PathBuf> = env::split_paths(path).collect();
    let exts: Vec<String> = if cfg!(windows) {
        let pathext = env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        std::iter::once(String::new())
            .filter(|_| Path::new(cmd).extension().is_some())
            .chain(pathext.split(';').filter(|e| !e.is_empty()).map(str::to_ascii_lowercase))
            .collect()
    } else {
        vec![String::new()]
    };
    dirs.iter().flat_map(|d| exts.iter().map(move |e| d.join(format!("{cmd}{e}")))).find(|p| p.is_file())
}

/// The program to hand to `Command::new`. Windows' process creation only finds
/// `.exe` files on its own, so `npx` must become the full path of `npx.cmd`.
/// `path` is the `PATH` the server will get, when it is not the daemon's own
/// (`mcp-lazy run` passes the client's environment).
pub fn program(cmd: &str, path: Option<&str>) -> PathBuf {
    if cfg!(windows) {
        let found = match path {
            Some(p) => resolve_in(cmd, std::ffi::OsStr::new(p)),
            None => resolve_command(cmd),
        };
        if let Some(p) = found {
            return p;
        }
    }
    PathBuf::from(cmd)
}
