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

/// Everything a real server started: on Unix its process group (it leads one,
/// see `own_process_group`), on Windows a job object it is put in right after
/// it starts. Killing only the server's own process would leave behind what a
/// launcher such as `npx`, `uvx` or `npx.cmd` (cmd.exe -> node.exe) started.
pub struct Group {
    #[cfg(unix)]
    pgid: i32,
    /// The job handle; `None` when the server could not be put in one.
    #[cfg(windows)]
    job: Option<isize>,
}

impl Group {
    /// The group of `child`, which was started with `own_process_group`.
    pub fn of(child: &Child) -> Group {
        #[cfg(unix)]
        {
            Group { pgid: child.id() as i32 }
        }
        #[cfg(windows)]
        {
            Group { job: job::assign(child) }
        }
    }

    /// Whether any process of the group is still running. On Windows without
    /// a job this is unknown, and false.
    pub fn alive(&self) -> bool {
        #[cfg(unix)]
        {
            signal::send(-self.pgid, 0)
        }
        #[cfg(windows)]
        {
            self.job.is_some_and(|j| job::active(j) > 0)
        }
    }

    /// Ask the whole group to stop (SIGTERM). Windows has no such request for
    /// a process without a window, so there this does nothing.
    pub fn terminate(&self) {
        #[cfg(unix)]
        signal::send(-self.pgid, signal::SIGTERM);
    }

    /// Kill the whole group.
    pub fn kill(&self) {
        #[cfg(unix)]
        signal::send(-self.pgid, signal::SIGKILL);
        #[cfg(windows)]
        if let Some(j) = self.job {
            job::terminate(j);
        }
    }
}

#[cfg(windows)]
impl Drop for Group {
    fn drop(&mut self) {
        if let Some(j) = self.job.take() {
            job::close(j);
        }
    }
}

#[cfg(unix)]
mod signal {
    pub const SIGTERM: i32 = 15;
    pub const SIGKILL: i32 = 9;
    const ESRCH: i32 = 3;

    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }

    /// `kill(pid, sig)`; true when the target exists (signal 0 only checks that).
    pub fn send(pid: i32, sig: i32) -> bool {
        // SAFETY: kill(2) takes plain integers and has no memory effects.
        let r = unsafe { kill(pid, sig) };
        r == 0 || std::io::Error::last_os_error().raw_os_error() != Some(ESRCH)
    }
}

#[cfg(windows)]
mod job {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    type Handle = *mut c_void;
    const JOB_OBJECT_BASIC_ACCOUNTING_INFORMATION: i32 = 1;

    #[repr(C)]
    #[derive(Default)]
    struct BasicAccounting {
        total_user_time: i64,
        total_kernel_time: i64,
        this_period_total_user_time: i64,
        this_period_total_kernel_time: i64,
        total_page_fault_count: u32,
        total_processes: u32,
        active_processes: u32,
        total_terminated_processes: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> Handle;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;
        fn QueryInformationJobObject(job: Handle, class: i32, info: *mut c_void, len: u32, ret: *mut u32) -> i32;
        fn CloseHandle(h: Handle) -> i32;
    }

    /// A new job holding `child`, and so every process it starts from now on.
    pub fn assign(child: &Child) -> Option<isize> {
        // SAFETY: plain Win32 calls on a job we create and the child's own
        // process handle, which `child` keeps open.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            if AssignProcessToJobObject(job, child.as_raw_handle() as Handle) == 0 {
                CloseHandle(job);
                return None;
            }
            Some(job as isize)
        }
    }

    pub fn active(job: isize) -> u32 {
        let mut info = BasicAccounting::default();
        // SAFETY: `info` is the structure this information class fills in.
        let ok = unsafe {
            QueryInformationJobObject(
                job as Handle,
                JOB_OBJECT_BASIC_ACCOUNTING_INFORMATION,
                (&mut info as *mut BasicAccounting).cast(),
                size_of::<BasicAccounting>() as u32,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 { 0 } else { info.active_processes }
    }

    pub fn terminate(job: isize) {
        // SAFETY: `job` is a job handle we own.
        unsafe { TerminateJobObject(job as Handle, 1) };
    }

    pub fn close(job: isize) {
        // SAFETY: `job` is a job handle we own, closed once.
        unsafe { CloseHandle(job as Handle) };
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

/// Make the reads and writes other threads are blocked in on this socket fail
/// now: on Windows, `shutdown` does not wake them.
#[cfg(windows)]
pub fn cancel_socket_io(s: &std::net::TcpStream) {
    use std::os::windows::io::AsRawSocket;
    hygiene::cancel_io(s.as_raw_socket() as hygiene::Handle);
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
        fn CancelIoEx(h: Handle, overlapped: *mut c_void) -> i32;
    }

    /// Cancel every operation pending on the file behind `h`, whichever thread
    /// or duplicate of the handle started it.
    pub fn cancel_io(h: Handle) {
        // SAFETY: CancelIoEx takes a handle and an optional OVERLAPPED (null: all
        // operations); with nothing pending or a stale handle it fails, harmlessly.
        unsafe { CancelIoEx(h, std::ptr::null_mut()) };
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
