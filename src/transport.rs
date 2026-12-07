//! The channel between `mcp-lazy connect` and the daemon.
//!
//! * Unix (Linux, macOS): a Unix socket, mode 0600, in a 0700 runtime directory.
//! * Windows: TCP on 127.0.0.1, on a port the OS picks. The daemon writes
//!   `PORT TOKEN` to an endpoint file in the user's own `%LOCALAPPDATA%`, which
//!   other users cannot read, and a client must send that 256-bit token as its
//!   first line before anything else is read. A local process of another user
//!   can open the port but cannot pass the token.
//!
//! `MCP_LAZY_TRANSPORT=tcp` selects the TCP transport on Unix as well, so the
//! Windows code path is tested on every platform.

use crate::paths::Paths;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};

const TOKEN_BYTES: usize = 32;
/// How long a new connection has to present its token.
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);

fn use_tcp() -> bool {
    cfg!(windows) || std::env::var("MCP_LAZY_TRANSPORT").is_ok_and(|v| v.eq_ignore_ascii_case("tcp"))
}

/// The file a client looks at to find the daemon.
pub fn endpoint(paths: &Paths) -> PathBuf {
    if use_tcp() { paths.socket.with_extension("endpoint") } else { paths.socket.clone() }
}

/// Remove the endpoint so no new client tries this daemon.
pub fn remove_endpoint(paths: &Paths) {
    let _ = fs::remove_file(endpoint(paths));
}

pub enum Stream {
    #[cfg(unix)]
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl Stream {
    pub fn try_clone(&self) -> io::Result<Stream> {
        match self {
            #[cfg(unix)]
            Stream::Unix(s) => s.try_clone().map(Stream::Unix),
            Stream::Tcp(s) => {
                let c = s.try_clone()?;
                // std makes the duplicate inheritable on Windows: keep it out of
                // the servers the daemon starts, or they would hold the connection open.
                #[cfg(windows)]
                crate::proc::socket_not_inheritable(&c);
                Ok(Stream::Tcp(c))
            }
        }
    }

    /// End the connection under the threads that are reading and writing it:
    /// their blocked calls return and later ones fail. `shutdown` alone does
    /// that everywhere but on Windows, where a blocked call stays blocked.
    pub fn hang_up(&self) {
        let _ = self.shutdown(Shutdown::Both);
        #[cfg(windows)]
        {
            let Stream::Tcp(s) = self;
            crate::proc::cancel_socket_io(s);
        }
    }

    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Stream::Unix(s) => s.shutdown(how),
            Stream::Tcp(s) => s.shutdown(how),
        }
    }
}

// Through a shared reference, like `&TcpStream`, so two threads can use one
// connection without duplicating its handle (see `connect::run_with`).
impl Read for &Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Stream::Unix(s) => (&*s).read(buf),
            Stream::Tcp(s) => (&*s).read(buf),
        }
    }
}

impl Write for &Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Stream::Unix(s) => (&*s).write(buf),
            Stream::Tcp(s) => (&*s).write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Stream::Unix(s) => (&*s).flush(),
            Stream::Tcp(s) => (&*s).flush(),
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&*self).read(buf)
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&*self).flush()
    }
}

/// Whether the endpoint can be trusted: it must be this user's, in a directory
/// no other user can change (see `paths::check_private_dir`). `NotFound` when
/// there is none yet.
fn check(paths: &Paths) -> io::Result<()> {
    crate::paths::check_private_dir(&paths.runtime_dir())?;
    crate::paths::check_own_file(&endpoint(paths))
}

/// The reason `check` refuses the endpoint; Ok when it is fine or not there yet.
pub fn refused(paths: &Paths) -> Result<(), String> {
    match check(paths) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.to_string()),
        _ => Ok(()),
    }
}

/// Connect to a running daemon. Fails (without starting one) when none is listening,
/// and before anything is sent when `check` refuses the endpoint.
pub fn connect(paths: &Paths) -> io::Result<Stream> {
    check(paths)?;
    #[cfg(unix)]
    if !use_tcp() {
        return UnixStream::connect(&paths.socket).map(Stream::Unix);
    }
    let text = fs::read_to_string(endpoint(paths))?;
    let (port, token) = text
        .trim()
        .split_once(' ')
        .and_then(|(p, t)| Some((p.parse::<u16>().ok()?, t)))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed endpoint file"))?;
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
    s.set_nodelay(true)?;
    s.write_all(format!("{token}\n").as_bytes())?;
    Ok(Stream::Tcp(s))
}

enum Inner {
    #[cfg(unix)]
    Unix(UnixListener),
    Tcp(TcpListener, Arc<String>),
}

pub struct Listener {
    inner: Inner,
}

/// An accepted connection that has not shown its token yet (TCP). `open` checks
/// it on the connection's own thread, so a silent client cannot stall `accept`.
pub enum Pending {
    /// Nothing to check (Unix socket).
    #[cfg(unix)]
    Ready(Stream),
    Tcp(TcpStream, Arc<String>),
}

fn random_token() -> io::Result<String> {
    let mut bytes = [0u8; TOKEN_BYTES];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(format!("no OS randomness: {e}")))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Compare without leaking, through timing, how much of the token was right.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Write `contents` to `path` so readers see either the old or the whole new file,
/// readable only by this user.
fn write_private(path: &std::path::Path, contents: &str) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    f.write_all(contents.as_bytes())?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path)
}

impl Listener {
    /// Listen at the endpoint. The caller holds the daemon lock, so any endpoint
    /// left behind belongs to a daemon that is gone.
    pub fn bind(paths: &Paths) -> Result<Listener, String> {
        let at = endpoint(paths);
        let _ = fs::remove_file(&at);
        #[cfg(unix)]
        if !use_tcp() {
            use std::os::unix::fs::PermissionsExt;
            let l = UnixListener::bind(&at).map_err(|e| format!("{}: {e}", at.display()))?;
            let _ = fs::set_permissions(&at, fs::Permissions::from_mode(0o600));
            return Ok(Listener { inner: Inner::Unix(l) });
        }
        let l = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| format!("127.0.0.1: {e}"))?;
        let port = l.local_addr().map_err(|e| e.to_string())?.port();
        let token = random_token().map_err(|e| e.to_string())?;
        write_private(&at, &format!("{port} {token}\n")).map_err(|e| format!("{}: {e}", at.display()))?;
        Ok(Listener { inner: Inner::Tcp(l, Arc::new(token)) })
    }

    /// Where it listens, for the log.
    pub fn describe(&self, paths: &Paths) -> String {
        match &self.inner {
            #[cfg(unix)]
            Inner::Unix(_) => paths.socket.display().to_string(),
            Inner::Tcp(l, _) => match l.local_addr() {
                Ok(a) => format!("{a} (endpoint {})", endpoint(paths).display()),
                Err(_) => endpoint(paths).display().to_string(),
            },
        }
    }

    pub fn accept(&self) -> io::Result<Pending> {
        match &self.inner {
            #[cfg(unix)]
            Inner::Unix(l) => l.accept().map(|(s, _)| Pending::Ready(Stream::Unix(s))),
            Inner::Tcp(l, token) => {
                let (s, _) = l.accept()?;
                let _ = s.set_nodelay(true);
                Ok(Pending::Tcp(s, Arc::clone(token)))
            }
        }
    }
}

impl Pending {
    /// The connection, once it has proved it belongs to this user.
    pub fn open(self) -> Result<Stream, String> {
        let (mut s, token) = match self {
            #[cfg(unix)]
            Pending::Ready(stream) => return Ok(stream),
            Pending::Tcp(s, token) => (s, token),
        };
        s.set_read_timeout(Some(AUTH_TIMEOUT)).map_err(|e| e.to_string())?;
        // Byte by byte: what follows the token belongs to the caller's reader.
        let mut line = Vec::with_capacity(TOKEN_BYTES * 2 + 1);
        let mut byte = [0u8; 1];
        while line.len() <= TOKEN_BYTES * 2 + 1 {
            match s.read(&mut byte) {
                Ok(1) if byte[0] == b'\n' => break,
                Ok(1) => line.push(byte[0]),
                _ => return Err("a connection closed before authenticating".into()),
            }
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        if !same(&line, token.as_bytes()) {
            let _ = s.shutdown(Shutdown::Both);
            return Err("rejected a connection with a wrong token".into());
        }
        s.set_read_timeout(None).map_err(|e| e.to_string())?;
        Ok(Stream::Tcp(s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_random_hex() {
        let (a, b) = (random_token().unwrap(), random_token().unwrap());
        assert_eq!(a.len(), 64);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn comparison() {
        assert!(same(b"abc", b"abc"));
        assert!(!same(b"abc", b"abd"));
        assert!(!same(b"abc", b"ab"));
    }
}
