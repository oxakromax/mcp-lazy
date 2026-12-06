//! Where mcp-lazy keeps its files.
//!
//! Linux and macOS: XDG base directories (`~/.config/mcp-lazy`, `~/.cache/mcp-lazy`,
//! `$XDG_RUNTIME_DIR`, or a private directory under the temp dir).
//! Windows: `%APPDATA%\mcp-lazy` for the configuration, `%LOCALAPPDATA%\mcp-lazy`
//! for the cache and the daemon's runtime files. The `XDG_*` variables still win
//! when they are set, on every platform.

use std::env;
use std::path::PathBuf;

pub struct Paths {
    /// `servers.json`: what each server name runs.
    pub config: PathBuf,
    /// Cached `initialize` and list answers, plus the daemon log.
    pub cache_dir: PathBuf,
    /// Where the daemon is reached: its Unix socket, or (TCP transport) the file
    /// naming its loopback port and token. See `transport`.
    pub socket: PathBuf,
    /// Lock that keeps a single daemon per user.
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
        let (config_home, cache_home, runtime);
        if cfg!(windows) {
            let local = var("LOCALAPPDATA").ok_or("LOCALAPPDATA is not set")?;
            config_home = var("XDG_CONFIG_HOME").or_else(|| var("APPDATA")).unwrap_or_else(|| local.clone());
            cache_home = var("XDG_CACHE_HOME").unwrap_or_else(|| local.clone());
            runtime = var("XDG_RUNTIME_DIR").unwrap_or_else(|| local.join("mcp-lazy").join("run"));
        } else {
            let home = home()?;
            config_home = var("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
            cache_home = var("XDG_CACHE_HOME").unwrap_or_else(|| home.join(".cache"));
            runtime = var("XDG_RUNTIME_DIR").unwrap_or_else(|| {
                let user = env::var("USER").unwrap_or_else(|_| "user".into());
                env::temp_dir().join(format!("mcp-lazy-{user}"))
            });
        }
        // Absolute, as the daemon leaves the directory it was started in.
        let (cache_home, runtime) = (absolute(cache_home), absolute(runtime));
        let cache_dir = cache_home.join("mcp-lazy");
        Ok(Paths {
            config: absolute(
                var("MCP_LAZY_CONFIG").unwrap_or_else(|| config_home.join("mcp-lazy").join("servers.json")),
            ),
            log: cache_dir.join("daemon.log"),
            cache_dir,
            socket: runtime.join("mcp-lazy.sock"),
            lock: runtime.join("mcp-lazy.lock"),
        })
    }

    /// The directory holding the socket (created 0700 when it is the /tmp fallback).
    pub fn runtime_dir(&self) -> PathBuf {
        self.socket.parent().map(PathBuf::from).unwrap_or_else(env::temp_dir)
    }
}
