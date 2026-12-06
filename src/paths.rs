//! Where mcp-lazy keeps its files.
//!
//! Linux and macOS: XDG base directories (`~/.config/mcp-lazy`, `~/.cache/mcp-lazy`,
//! `$XDG_RUNTIME_DIR`, or a private directory under the temp dir).
//! Windows: `%APPDATA%\mcp-lazy` for the configuration, `%LOCALAPPDATA%\mcp-lazy`
//! for the cache and the daemon's runtime files. The `XDG_*` variables still win
//! when they are set, on every platform.

use crate::sha256;
use std::env;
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

    /// The directory holding the socket (created 0700 when it is the /tmp fallback).
    pub fn runtime_dir(&self) -> PathBuf {
        self.socket.parent().map(PathBuf::from).unwrap_or_else(env::temp_dir)
    }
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
}
