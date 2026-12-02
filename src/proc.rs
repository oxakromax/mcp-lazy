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

/// Handle hygiene on Windows, where a new process inherits every inheritable
/// handle of its parent, not only the three it is given as stdin/stdout/stderr,
/// and where a process's own stdio handles are inheritable.
///
/// `mcp-lazy connect` starts the daemon, which lives on. If the daemon inherited
/// the connector's stdout, the client would never see end-of-file on it once
/// the connector exits (Node, for one, waits for that before it reports the
/// process closed). So `connect`, `run`, `hub` and `daemon` make their own stdio
/// non-inheritable first thing; what they start gets its stdio explicitly (the
/// daemon a log file and NUL, servers pipes of their own). Only the handle's
/// flag changes: nothing here waits on the pipe itself. Rust already opens
/// everything close-on-exec on Unix, so nothing is needed there.
pub fn handle_hygiene() {
    #[cfg(windows)]
    hygiene::stdio_not_inheritable();
}

/// Keep a socket handle (e.g. a `try_clone` duplicate, which std makes
/// inheritable on Windows) out of the processes we start.
#[cfg(windows)]
pub fn socket_not_inheritable(s: &std::net::TcpStream) {
    use std::os::windows::io::AsRawSocket;
    hygiene::not_inheritable(s.as_raw_socket() as hygiene::Handle);
}

#[cfg(windows)]
mod hygiene {
    use std::ffi::c_void;

    pub type Handle = *mut c_void;
    const HANDLE_FLAG_INHERIT: u32 = 0x1;
    // STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE: (DWORD)-10, -11, -12.
    const STD_HANDLES: [u32; 3] = [-10i32 as u32, -11i32 as u32, -12i32 as u32];

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(which: u32) -> Handle;
        fn SetHandleInformation(h: Handle, mask: u32, flags: u32) -> i32;
    }

    /// Clear the inherit flag. This only touches this process's handle table.
    pub fn not_inheritable(h: Handle) {
        // SAFETY: SetHandleInformation only changes a flag in our own handle
        // table; for a value that is not an open handle it fails, harmlessly.
        unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0) };
    }

    pub fn stdio_not_inheritable() {
        for which in STD_HANDLES {
            // SAFETY: GetStdHandle only reads this process's standard handle slots.
            let h = unsafe { GetStdHandle(which) };
            if !h.is_null() && h as isize != -1 {
                not_inheritable(h);
            }
        }
    }
}
