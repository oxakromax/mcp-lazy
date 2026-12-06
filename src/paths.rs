//! Where mcp-lazy keeps its files.
//!
//! Linux and macOS: XDG base directories (`~/.config/mcp-lazy`, `~/.cache/mcp-lazy`,
//! `$XDG_RUNTIME_DIR`, or a private directory under the temp dir).
//! Windows: `%APPDATA%\mcp-lazy` for the configuration, `%LOCALAPPDATA%\mcp-lazy`
//! for the cache and the daemon's runtime files. The `XDG_*` variables still win
//! when they are set, on every platform.

use crate::sha256;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub struct Paths {
    /// `servers.json`: what each server name runs.
    pub config: PathBuf,
    /// Cached `initialize` and list answers, plus the daemon log.
    pub cache_dir: PathBuf,
    /// Where the daemon is reached: its Unix socket, or (TCP transport) the file
    /// naming its loopback port and token. See `transport`. Named after `config`
    /// (see `daemon_name`).
    pub socket: PathBuf,
    /// Lock that keeps a single daemon per user and `config`.
    pub lock: PathBuf,
    pub log: PathBuf,
}

fn var(name: &str) -> Option<PathBuf> {
    env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// `p` relative to the current directory, if it is not absolute already.
fn absolute(p: PathBuf) -> PathBuf {
    std::path::absolute(&p).unwrap_or(p)
}

/// The name of the daemon's socket, lock and endpoint files: `mcp-lazy` for the
/// default servers.json, `mcp-lazy-HASH` for any other. A daemon serves the one
/// file it was started with, so each file gets its own; the default keeps the
/// names older versions use.
fn daemon_name(config: &Path, default: &Path) -> String {
    if config == default {
        return "mcp-lazy".into();
    }
    let hash = sha256::hex_digest(config.to_string_lossy().as_bytes());
    format!("mcp-lazy-{}", hash.get(..8).unwrap_or(&hash))
}

/// The user's home directory.
pub fn home() -> Result<PathBuf, String> {
    if cfg!(windows) {
        var("USERPROFILE").or_else(|| var("HOME")).ok_or_else(|| "USERPROFILE is not set".into())
    } else {
        var("HOME").ok_or_else(|| "HOME is not set".into())
    }
}

impl Paths {
    pub fn new() -> Result<Paths, String> {
        // `default_config_home`: where the configuration is when no variable moves it.
        let (default_config_home, cache_home, runtime);
        if cfg!(windows) {
            let local = var("LOCALAPPDATA").ok_or("LOCALAPPDATA is not set")?;
            default_config_home = var("APPDATA").unwrap_or_else(|| local.clone());
            cache_home = var("XDG_CACHE_HOME").unwrap_or_else(|| local.clone());
            runtime = var("XDG_RUNTIME_DIR").unwrap_or_else(|| local.join("mcp-lazy").join("run"));
        } else {
            let home = home()?;
            default_config_home = home.join(".config");
            cache_home = var("XDG_CACHE_HOME").unwrap_or_else(|| home.join(".cache"));
            runtime = var("XDG_RUNTIME_DIR").unwrap_or_else(|| {
                let user = env::var("USER").unwrap_or_else(|_| "user".into());
                env::temp_dir().join(format!("mcp-lazy-{user}"))
            });
        }
        let config_home = var("XDG_CONFIG_HOME").unwrap_or_else(|| default_config_home.clone());
        // Absolute, as the daemon leaves the directory it was started in.
        let (cache_home, runtime) = (absolute(cache_home), absolute(runtime));
        let cache_dir = cache_home.join("mcp-lazy");
        let servers_json = |home: PathBuf| absolute(home.join("mcp-lazy").join("servers.json"));
        let config = var("MCP_LAZY_CONFIG").map(absolute).unwrap_or_else(|| servers_json(config_home));
        let daemon = daemon_name(&config, &servers_json(default_config_home));
        Ok(Paths {
            config,
            log: cache_dir.join("daemon.log"),
            cache_dir,
            socket: runtime.join(format!("{daemon}.sock")),
            lock: runtime.join(format!("{daemon}.lock")),
        })
    }

    /// The directory holding the socket (see `check_private_dir`).
    pub fn runtime_dir(&self) -> PathBuf {
        self.socket.parent().map(PathBuf::from).unwrap_or_else(env::temp_dir)
    }
}

#[cfg(unix)]
fn euid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: geteuid(2) takes nothing, always succeeds and has no memory effects.
    unsafe { geteuid() }
}

#[cfg(unix)]
fn refuse(path: &Path, problem: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "refusing to use {}: it {problem} (the daemon's socket must be yours, in a directory of yours that \
             no one else can change). Remove it, or set XDG_RUNTIME_DIR to a directory only you can write to",
            path.display()
        ),
    )
}

/// The runtime directory must be a real directory (not a symlink) of this user
/// that no one else can write to: whoever can change it can replace the socket
/// and read what connectors send, `run`'s whole environment included. A missing
/// directory is `NotFound`; any other refusal is `PermissionDenied`.
pub fn check_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = fs::symlink_metadata(dir)?;
        if m.file_type().is_symlink() {
            return Err(refuse(dir, "is a symbolic link"));
        }
        if !m.is_dir() {
            return Err(refuse(dir, "is not a directory"));
        }
        if m.uid() != euid() {
            return Err(refuse(dir, &format!("belongs to uid {}, not to you (uid {})", m.uid(), euid())));
        }
        if m.mode() & 0o022 != 0 {
            return Err(refuse(dir, &format!("can be written by other users (mode {:o})", m.mode() & 0o7777)));
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// The socket (or endpoint file) found in the runtime directory must be this user's.
pub fn check_own_file(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = fs::symlink_metadata(path)?;
        if m.uid() != euid() {
            return Err(refuse(path, &format!("belongs to uid {}, not to you (uid {})", m.uid(), euid())));
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Create `dir` if needed and make it readable only by this user: the cache holds
/// server output and tool lists. An existing one is tightened.
pub fn private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(dir).is_ok_and(|m| m.permissions().mode() & 0o077 != 0) {
            // Best effort: some file systems refuse modes, and the files inside are 0600 anyway.
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
    }
    Ok(())
}

/// Open `path` with `opts`, creating it readable only by this user (0600), and
/// tighten a file made earlier with looser permissions.
pub fn open_private(path: &Path, opts: &mut fs::OpenOptions) -> io::Result<fs::File> {
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(opts, 0o600);
    let f = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if f.metadata().is_ok_and(|m| m.permissions().mode() & 0o077 != 0) {
            let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
        }
    }
    Ok(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_daemon_per_servers_json() {
        let default = Path::new("/home/me/.config/mcp-lazy/servers.json");
        assert_eq!(daemon_name(default, default), "mcp-lazy");
        assert_eq!(daemon_name(Path::new("/home/me/.config/mcp-lazy//servers.json"), default), "mcp-lazy");
        let a = daemon_name(Path::new("/work/a/servers.json"), default);
        assert!(a.len() == 17 && a.starts_with("mcp-lazy-"), "{a}");
        assert_eq!(a, daemon_name(Path::new("/work/a/servers.json"), default));
        assert_ne!(a, daemon_name(Path::new("/work/b/servers.json"), default));
    }

    #[cfg(unix)]
    #[test]
    fn someone_elses_directory_and_files_are_refused() {
        if euid() == 0 {
            return; // root owns `/`; the e2e tests cover the other refusals
        }
        for e in [check_private_dir(Path::new("/")).unwrap_err(), check_own_file(Path::new("/")).unwrap_err()] {
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
            assert!(e.to_string().contains("belongs to uid 0"), "{e}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_directory_is_not_found() {
        let e = check_private_dir(Path::new("/nonexistent/mcp-lazy-test")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
    }
}
