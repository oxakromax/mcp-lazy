//! Where mcp-lazy keeps its files (XDG base directories).

use std::env;
use std::path::PathBuf;

pub struct Paths {
    /// `servers.json`: what each server name runs.
    pub config: PathBuf,
    /// Cached `initialize` and list answers, plus the daemon log.
    pub cache_dir: PathBuf,
    /// Unix socket the daemon listens on.
    pub socket: PathBuf,
    /// Lock that keeps a single daemon per user.
    pub lock: PathBuf,
    pub log: PathBuf,
}

fn var(name: &str) -> Option<PathBuf> {
    env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

impl Paths {
    pub fn new() -> Result<Paths, String> {
        let home = var("HOME").ok_or("HOME is not set")?;
        let config_home = var("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
        let cache_home = var("XDG_CACHE_HOME").unwrap_or_else(|| home.join(".cache"));
        let runtime = match var("XDG_RUNTIME_DIR") {
            Some(dir) => dir,
            None => {
                let user = env::var("USER").unwrap_or_else(|_| "user".into());
                env::temp_dir().join(format!("mcp-lazy-{user}"))
            }
        };
        let cache_dir = cache_home.join("mcp-lazy");
        Ok(Paths {
            config: var("MCP_LAZY_CONFIG").unwrap_or_else(|| config_home.join("mcp-lazy/servers.json")),
            log: cache_dir.join("daemon.log"),
            cache_dir,
            socket: runtime.join("mcp-lazy.sock"),
            lock: runtime.join("mcp-lazy.lock"),
        })
    }

    /// The directory holding the socket (created 0700 when it is the /tmp fallback).
    pub fn runtime_dir(&self) -> PathBuf {
        self.socket.parent().map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"))
    }
}
