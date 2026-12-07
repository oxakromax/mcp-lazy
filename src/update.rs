//! `mcp-lazy update`: install the newest release from GitHub, and the daily check
//! that tells you one is out.
//!
//! Trust does not rest on the download channel: `SHA256SUMS` must carry a
//! minisign signature by the release key embedded below (with the release's tag
//! in its trusted comment, so an old signed file cannot pass for a new release),
//! and the binary must match its line in that file. Downloads use the system
//! `curl` (shipped with macOS and Windows 10+), which keeps TLS out of this binary.
//!
//! The running executable is replaced atomically: on Unix by renaming the new
//! file over it; on Windows, where a running `.exe` cannot be overwritten but can
//! be renamed, by moving it aside to `mcp-lazy.exe.old` first. Then the daemon is
//! asked to retire: it stops taking connections and exits when its open sessions
//! end, and the next `connect` starts the new binary.

use crate::log::now_utc;
use crate::paths::Paths;
use crate::{daemon, sha256, transport};
use minisign_verify::{PublicKey, Signature};
use serde_json::{Value, json};
use std::cmp::Ordering;
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const REPO_API: &str = "https://api.github.com/repos/oxakromax/mcp-lazy";
/// The release signing key (`minisign.pub`).
const PUBLIC_KEY: &str = "RWT4xE9CdQHZsSZPKI+K+OOUYMISw1r8ljsBiDv/oo7PlE6Nd55HVBo3";
const CHECK_EVERY: Duration = Duration::from_secs(24 * 3600);
const CURRENT: &str = env!("CARGO_PKG_VERSION");

const USAGE: &str = "\
mcp-lazy update [--check] [--version vX.Y.Z] [--force]
  --check            only say whether a newer release exists
  --version vX.Y.Z   install that release (also pre-releases and older ones)
  --force            reinstall even when already at that version
";

/// The release assets that run on this machine, best first.
///
/// Windows on ARM runs x86_64 binaries emulated, so an x86_64 `mcp-lazy` there
/// asks the OS for the real architecture: the next update moves it to the native
/// build. The x86_64 build stays as a fallback for releases made before there
/// was a Windows ARM64 one.
pub fn asset_names() -> Vec<String> {
    let os = match env::consts::OS {
        "linux" => "linux",
        "macos" => "macos",
        "windows" => "windows",
        _ => return Vec::new(),
    };
    let archs: &[&str] = match (os, native_arch()) {
        ("windows", "aarch64") => &["aarch64", "x86_64"],
        (_, "x86_64") => &["x86_64"],
        (_, "aarch64") => &["aarch64"],
        _ => &[],
    };
    archs.iter().map(|arch| format!("mcp-lazy-{os}-{arch}{}", env::consts::EXE_SUFFIX)).collect()
}

/// The machine's architecture, which differs from this build's under emulation.
fn native_arch() -> &'static str {
    #[cfg(windows)]
    if win::native_is_arm64() {
        return "aarch64";
    }
    env::consts::ARCH
}

#[cfg(windows)]
mod win {
    use std::ffi::{c_char, c_void};

    const IMAGE_FILE_MACHINE_ARM64: u16 = 0xAA64;
    type IsWow64Process2 = unsafe extern "system" fn(*mut c_void, *mut u16, *mut u16) -> i32;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
        fn GetCurrentProcess() -> *mut c_void;
    }

    /// Whether Windows itself is ARM64. `IsWow64Process2` (Windows 10 1709 and
    /// later) is looked up at run time so the binary still starts without it.
    pub fn native_is_arm64() -> bool {
        let kernel32: Vec<u16> = "kernel32.dll\0".encode_utf16().collect();
        // SAFETY: kernel32 is loaded in every process; GetProcAddress returns null
        // when the export is missing, and a non-null result has the documented
        // IsWow64Process2 signature. Both out-pointers point at live locals.
        unsafe {
            let module = GetModuleHandleW(kernel32.as_ptr());
            if module.is_null() {
                return false;
            }
            let f = GetProcAddress(module, c"IsWow64Process2".as_ptr());
            if f.is_null() {
                return false;
            }
            let f: IsWow64Process2 = std::mem::transmute(f);
            let (mut process, mut native) = (0u16, 0u16);
            f(GetCurrentProcess(), &mut process, &mut native) != 0 && native == IMAGE_FILE_MACHINE_ARM64
        }
    }
}

/// The first of `candidates` that `SHA256SUMS` lists, with its hash.
fn pick_asset(candidates: &[String], sums: &str) -> Option<(String, String)> {
    candidates.iter().find_map(|name| Some((name.clone(), expected_hash(sums, name)?)))
}

/// A semantic version: `1.2.3` or `1.2.3-rc.1` (a leading `v` is ignored).
#[derive(Debug, PartialEq, Eq)]
pub struct Version {
    core: [u64; 3],
    pre: Vec<String>,
}

impl Version {
    pub fn parse(s: &str) -> Option<Version> {
        let s = s.strip_prefix('v').unwrap_or(s);
        let s = s.split('+').next()?;
        let (core, pre) = match s.split_once('-') {
            Some((c, p)) => (c, p.split('.').map(String::from).collect()),
            None => (s, Vec::new()),
        };
        let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
        let v = Version { core: [parts.next()??, parts.next()??, parts.next()??], pre };
        if parts.next().is_some() || v.pre.iter().any(String::is_empty) {
            return None;
        }
        Some(v)
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Version) -> Ordering {
        self.core.cmp(&other.core).then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => {
                for (a, b) in self.pre.iter().zip(&other.pre) {
                    let o = match (a.parse::<u64>(), b.parse::<u64>()) {
                        (Ok(x), Ok(y)) => x.cmp(&y),
                        (Ok(_), Err(_)) => Ordering::Less,
                        (Err(_), Ok(_)) => Ordering::Greater,
                        (Err(_), Err(_)) => a.cmp(b),
                    };
                    if o != Ordering::Equal {
                        return o;
                    }
                }
                self.pre.len().cmp(&other.pre.len())
            }
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Version) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

pub struct Release {
    pub tag: String,
    pub version: Version,
    assets: Vec<(String, String)>,
}

impl Release {
    fn url(&self, name: &str) -> Result<&str, String> {
        self.assets
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, u)| u.as_str())
            .ok_or_else(|| format!("release {} has no {name}", self.tag))
    }
}

fn api_base() -> String {
    env::var("MCP_LAZY_UPDATE_API").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| REPO_API.into())
}

fn public_key() -> String {
    #[cfg(feature = "test-support")]
    if let Ok(k) = env::var("MCP_LAZY_UPDATE_PUBKEY") {
        return k;
    }
    PUBLIC_KEY.into()
}

/// Fetch `url` with curl, into `to` or into memory.
fn curl(url: &str, to: Option<&Path>) -> Result<Vec<u8>, String> {
    let protocols = if cfg!(feature = "test-support") { "=https,file" } else { "=https" };
    let mut cmd = Command::new("curl");
    cmd.args(["-fsSL", "--proto", protocols, "--proto-redir", "=https"])
        .args(["--retry", "2", "--connect-timeout", "20", "--max-time", "600"])
        .args(["-H", &format!("User-Agent: mcp-lazy/{CURRENT}")])
        .stdin(Stdio::null());
    if url.starts_with(&api_base()) {
        cmd.args(["-H", "Accept: application/vnd.github+json"]);
    }
    // A token lifts GitHub's rate limit for anonymous API calls (shared IPs, CI).
    // Only for the real GitHub API, and through stdin, so it never shows in `ps`.
    let token = env::var("GITHUB_TOKEN").ok().filter(|t| !t.is_empty() && url.starts_with(REPO_API));
    if token.is_some() {
        cmd.args(["-H", "@-"]).stdin(Stdio::piped());
    }
    if let Some(p) = to {
        cmd.arg("-o").arg(p);
    }
    let mut child = cmd.arg(url).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => "`curl` was not found on PATH; install it and try again".to_string(),
        _ => format!("cannot run curl: {e}"),
    })?;
    if let (Some(t), Some(mut stdin)) = (token, child.stdin.take()) {
        let _ = writeln!(stdin, "Authorization: Bearer {t}");
    }
    let out = child.wait_with_output().map_err(|e| format!("curl: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("downloading {url}: {}", err.trim()));
    }
    Ok(out.stdout)
}

/// The HTTP status in a `curl -f` error ("The requested URL returned error: 403").
fn http_status(err: &str) -> Option<u16> {
    let rest = &err[err.find("returned error: ")? + "returned error: ".len()..];
    rest.get(..3)?.parse().ok()
}

/// What a 403 or 429 from the GitHub API most likely means, and what to do about it.
fn refused(code: u16, token: bool, err: &str) -> String {
    let why = if token {
        "with GITHUB_TOKEN set this is usually that token's own rate limit, or a token GitHub does not \
accept (expired, or restricted by its organization); try again later, or with another token"
    } else {
        "this is usually GitHub's limit of 60 API requests an hour for callers without a token, shared by \
everyone behind your IP address (common on shared networks, VPNs and CI); try again within the hour, \
or give a GitHub token, which needs no scopes: GITHUB_TOKEN=... mcp-lazy update"
    };
    format!("GitHub refused the request (HTTP {code}): {why}. ({err})")
}

/// The latest release, or the one tagged `tag`.
pub fn fetch_release(tag: Option<&str>) -> Result<Release, String> {
    let url = match tag {
        Some(t) => format!("{}/releases/tags/{t}", api_base()),
        None => format!("{}/releases/latest", api_base()),
    };
    let token = env::var("GITHUB_TOKEN").is_ok_and(|t| !t.is_empty());
    let body = curl(&url, None).map_err(|e| match (http_status(&e), tag) {
        (Some(404), None) => "no release has been published yet (pre-releases are only installed \
                              with --version vX.Y.Z-rc.N)"
            .to_string(),
        (Some(404), Some(t)) => format!("there is no release {t}"),
        (Some(code @ (403 | 429)), _) => refused(code, token, &e),
        _ => e,
    })?;
    let v: Value = serde_json::from_slice(&body).map_err(|e| format!("{url}: {e}"))?;
    let tag = v["tag_name"].as_str().ok_or_else(|| format!("{url}: no tag_name"))?.to_string();
    let version = Version::parse(&tag).ok_or_else(|| format!("release tag {tag:?} is not a version"))?;
    let assets = v["assets"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| {
                    Some((x["name"].as_str()?.to_string(), x["browser_download_url"].as_str()?.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Release { tag, version, assets })
}

/// The hash `SHA256SUMS` gives for `name` (`sha256sum` format).
fn expected_hash(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let (hash, file) = l.split_once(char::is_whitespace)?;
        let file = file.trim_start().trim_start_matches('*');
        (file == name && hash.len() == 64).then(|| hash.to_ascii_lowercase())
    })
}

/// Check the signature on `SHA256SUMS` and that it was made for `tag`.
fn verify_sums(sums: &[u8], sig: &[u8], tag: &str) -> Result<(), String> {
    let pk = PublicKey::from_base64(&public_key()).map_err(|e| format!("bad release key: {e}"))?;
    let sig_text = std::str::from_utf8(sig).map_err(|_| "SHA256SUMS.minisig is not text".to_string())?;
    let sig = Signature::decode(sig_text).map_err(|e| format!("SHA256SUMS.minisig: {e}"))?;
    pk.verify(sums, &sig, false).map_err(|e| format!("SHA256SUMS is not signed by the release key: {e}"))?;
    let want = format!("mcp-lazy {tag}");
    if sig.trusted_comment() != want {
        return Err(format!("SHA256SUMS was signed for {:?}, not {want:?}", sig.trusted_comment()));
    }
    Ok(())
}

/// The executable to replace: the real file, not a symlink to it.
fn installed_exe() -> Result<PathBuf, String> {
    let exe = env::current_exe().map_err(|e| format!("cannot find my own executable: {e}"))?;
    if cfg!(windows) { Ok(exe) } else { fs::canonicalize(&exe).map_err(|e| format!("{}: {e}", exe.display())) }
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "mcp-lazy".into())
}

/// Move the new file into place.
fn replace(new: &Path, exe: &Path) -> Result<(), String> {
    if cfg!(windows) {
        // A running .exe cannot be overwritten or deleted, but it can be renamed.
        let mut old = exe.with_file_name(format!("{}.old", file_name(exe)));
        if old.exists() && fs::remove_file(&old).is_err() {
            // Still in use by an old process: pick a fresh name.
            let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            old = exe.with_file_name(format!("{}.old{stamp}", file_name(exe)));
        }
        fs::rename(exe, &old).map_err(|e| format!("cannot move {} aside: {e}", exe.display()))?;
        if let Err(e) = fs::rename(new, exe) {
            let _ = fs::rename(&old, exe);
            return Err(format!("cannot put the new version at {}: {e}", exe.display()));
        }
        Ok(())
    } else {
        fs::rename(new, exe).map_err(|e| format!("cannot replace {}: {e}", exe.display()))
    }
}

/// Remove executables left aside by an update on Windows (no-op elsewhere).
pub fn cleanup_old() {
    let Ok(exe) = env::current_exe() else { return };
    let (Some(dir), prefix) = (exe.parent(), format!("{}.old", file_name(&exe))) else { return };
    let Ok(entries) = fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        if e.file_name().to_string_lossy().starts_with(&prefix) {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// Download, verify and install `release` over the running executable.
pub fn install(release: &Release) -> Result<PathBuf, String> {
    let names = asset_names();
    let first = names.first().ok_or("no release is built for this platform")?;
    let exe = installed_exe()?;
    let dir = exe.parent().ok_or("the executable has no directory")?;
    let sums = curl(release.url("SHA256SUMS")?, None)?;
    let sig = curl(release.url("SHA256SUMS.minisig")?, None)?;
    verify_sums(&sums, &sig, &release.tag)?;
    let (name, want) = pick_asset(&names, &String::from_utf8_lossy(&sums))
        .ok_or_else(|| format!("SHA256SUMS has no line for {first}"))?;

    // Next to the executable, so the final rename stays on one filesystem.
    let tmp = dir.join(format!("mcp-lazy.new{}", env::consts::EXE_SUFFIX));
    let result = (|| {
        curl(release.url(&name)?, Some(&tmp))?;
        let got = sha256::hex_digest(&fs::read(&tmp).map_err(|e| e.to_string())?);
        if got != want {
            return Err(format!("{name}: SHA-256 is {got}, SHA256SUMS says {want}"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        }
        // It must run here and be the version we asked for.
        let out = Command::new(&tmp)
            .arg("--version")
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("the new binary does not run here: {e}"))?;
        let said = String::from_utf8_lossy(&out.stdout);
        let expect = format!("mcp-lazy {}", release.tag.trim_start_matches('v'));
        if said.lines().next().map(str::trim) != Some(expect.as_str()) {
            return Err(format!("the new binary says {:?}, expected {expect:?}", said.trim()));
        }
        replace(&tmp, &exe)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map(|()| exe)
}

/// Ask the running daemon to hand over to the new binary.
pub fn retire_daemon(paths: &Paths) -> &'static str {
    if transport::refused(paths).is_err() {
        return "the daemon's runtime directory is not safe to use; `mcp-lazy status` says why";
    }
    let Ok(mut s) = transport::connect(paths) else { return "no daemon was running" };
    if s.write_all(format!("{}\n", daemon::RETIRE).as_bytes()).is_err() {
        return "the daemon did not answer; it will be replaced after it idles out";
    }
    let mut line = String::new();
    let _ = BufReader::new(s).read_line(&mut line);
    if line.trim() == "ok" {
        "the daemon will hand over to the new version as its open sessions end"
    } else {
        "the running daemon is an older version; it is replaced after it idles out (or kill it)"
    }
}

pub fn run(args: &[String]) -> Result<(), String> {
    let (mut check, mut force, mut tag) = (false, false, None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--check" => check = true,
            "--force" => force = true,
            "--version" => {
                let t = it
                    .next()
                    .filter(|t| !t.is_empty() && !t.starts_with("--"))
                    .ok_or("--version needs a tag, like v0.2.0")?;
                tag = Some(if t.starts_with('v') { t.clone() } else { format!("v{t}") });
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(());
            }
            other => return Err(format!("unknown option {other}\n{USAGE}")),
        }
    }
    cleanup_old();
    let current = Version::parse(CURRENT).ok_or("bad own version")?;
    let release = fetch_release(tag.as_deref())?;
    let paths = Paths::new()?;
    let _ = record_check(&paths, &release.tag);
    if check {
        match release.version.cmp(&current) {
            Ordering::Greater => println!("mcp-lazy {} is available (you have {CURRENT})", release.tag),
            _ => println!("mcp-lazy {CURRENT} is up to date (latest: {})", release.tag),
        }
        return Ok(());
    }
    let newer = release.version > current;
    if !force && (release.version == current || (tag.is_none() && !newer)) {
        println!("mcp-lazy {CURRENT} is up to date (latest: {})", release.tag);
        return Ok(());
    }
    println!("installing mcp-lazy {} (you have {CURRENT})...", release.tag);
    let exe = install(&release)?;
    println!("installed {} at {}", release.tag, exe.display());
    println!("{}", retire_daemon(&paths));
    Ok(())
}

// ---- the daily check -------------------------------------------------------

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn stamp_file(paths: &Paths) -> PathBuf {
    paths.cache_dir.join("update-check.json")
}

fn record_check(paths: &Paths, latest: &str) -> std::io::Result<()> {
    crate::paths::private_dir(&paths.cache_dir)?;
    let mut f =
        crate::paths::open_private(&stamp_file(paths), fs::OpenOptions::new().write(true).create(true).truncate(true))?;
    f.write_all(json!({"checked": now_secs(), "latest": latest}).to_string().as_bytes())
}

fn flag(name: &str) -> bool {
    env::var(name).is_ok_and(|v| !v.is_empty() && v != "0")
}

fn note(paths: &Paths, msg: &str) {
    let _ = writeln!(std::io::stderr(), "mcp-lazy: {msg}");
    if let Ok(mut f) = crate::paths::open_private(&paths.log, fs::OpenOptions::new().create(true).append(true)) {
        let _ = writeln!(f, "{} {msg}", now_utc());
    }
}

/// At most once a day (across all `connect`s), look for a newer release on a
/// background thread. By default it only says so, on `connect`'s stderr (which
/// clients keep in their MCP logs) and in the daemon log. With
/// `MCP_LAZY_AUTO_UPDATE=1` it installs it. `MCP_LAZY_NO_UPDATE_CHECK=1` turns
/// the check off.
pub fn check_in_background(paths: &Paths) {
    if flag("MCP_LAZY_NO_UPDATE_CHECK") {
        return;
    }
    let due = |paths: &Paths| {
        let last = fs::read_to_string(stamp_file(paths))
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v["checked"].as_u64())
            .unwrap_or(0);
        now_secs().saturating_sub(last) >= CHECK_EVERY.as_secs()
    };
    if !due(paths) {
        return;
    }
    thread::spawn(move || {
        let Ok(paths) = Paths::new() else { return };
        let _ = crate::paths::private_dir(&paths.cache_dir);
        let Ok(lockfile) = crate::paths::open_private(
            &paths.cache_dir.join("update-check.lock"),
            fs::OpenOptions::new().create(true).truncate(false).write(true),
        ) else {
            return;
        };
        if lockfile.try_lock().is_err() || !due(&paths) {
            return;
        }
        // Claim today's check first, so a failure is not retried by every connect.
        let _ = record_check(&paths, "");
        let Ok(release) = fetch_release(None) else { return };
        let _ = record_check(&paths, &release.tag);
        let Some(current) = Version::parse(CURRENT) else { return };
        if release.version <= current {
            return;
        }
        if flag("MCP_LAZY_AUTO_UPDATE") {
            match install(&release) {
                Ok(_) => note(&paths, &format!("updated to {} ({})", release.tag, retire_daemon(&paths))),
                Err(e) => note(&paths, &format!("automatic update to {} failed: {e}", release.tag)),
            }
        } else {
            note(&paths, &format!("{} is available (you have {CURRENT}); run `mcp-lazy update`", release.tag));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    #[test]
    fn versions_order_like_semver() {
        assert!(v("v0.2.0") > v("0.1.9"));
        assert!(v("1.0.0") > v("1.0.0-rc.2"));
        assert!(v("1.0.0-rc.10") > v("1.0.0-rc.2"));
        assert!(v("1.0.0-rc.1") > v("1.0.0-beta.5"));
        assert!(v("1.0.0-alpha") < v("1.0.0-alpha.1"));
        assert_eq!(v("v1.2.3"), v("1.2.3+build"));
        assert!(Version::parse("1.2").is_none());
        assert!(Version::parse("1.2.3.4").is_none());
        assert!(Version::parse("v1.x.3").is_none());
    }

    #[test]
    fn a_refused_api_call_says_why() {
        let e = "downloading https://api.github.com/x: curl: (22) The requested URL returned error: 403";
        assert_eq!(http_status(e), Some(403));
        assert_eq!(http_status("curl: (6) Could not resolve host"), None);
        let anon = refused(403, false, e);
        assert!(
            anon.contains("60 API requests an hour") && anon.contains("GITHUB_TOKEN=... mcp-lazy update"),
            "{anon}"
        );
        assert!(anon.ends_with("error: 403)"), "keeps curl's own message: {anon}");
        let with = refused(429, true, e);
        assert!(with.contains("HTTP 429") && with.contains("that token's own rate limit"), "{with}");
    }

    #[test]
    fn sums_lines() {
        let h = "a".repeat(64);
        let sums = format!("{h}  mcp-lazy-linux-x86_64\n{}  *mcp-lazy-windows-x86_64.exe\n", "B".repeat(64));
        assert_eq!(expected_hash(&sums, "mcp-lazy-linux-x86_64"), Some(h));
        assert_eq!(expected_hash(&sums, "mcp-lazy-windows-x86_64.exe"), Some("b".repeat(64)));
        assert_eq!(expected_hash(&sums, "mcp-lazy-linux"), None);
    }

    #[test]
    fn this_platform_has_an_asset() {
        if cfg!(any(target_os = "linux", target_os = "macos", target_os = "windows")) {
            let names = asset_names();
            assert!(!names.is_empty() && names.iter().all(|n| n.starts_with("mcp-lazy-")), "{names:?}");
        }
    }

    #[test]
    fn this_build_is_a_candidate_here() {
        // Whatever the machine, the build that is running can always replace itself.
        if cfg!(any(target_os = "linux", target_os = "macos", target_os = "windows")) {
            let own = format!("mcp-lazy-{}-{}{}", env::consts::OS, env::consts::ARCH, env::consts::EXE_SUFFIX);
            assert!(asset_names().contains(&own), "{:?}", asset_names());
        }
    }

    #[test]
    fn picks_the_first_listed_asset() {
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let arm = "mcp-lazy-windows-aarch64.exe".to_string();
        let x64 = "mcp-lazy-windows-x86_64.exe".to_string();
        let both = format!("{a}  {x64}\n{b}  {arm}\n");
        let old = format!("{a}  {x64}\n");
        let candidates = [arm.clone(), x64.clone()];
        assert_eq!(pick_asset(&candidates, &both), Some((arm, b)));
        assert_eq!(pick_asset(&candidates, &old), Some((x64, a.clone())));
        assert_eq!(pick_asset(&candidates, &format!("{a}  mcp-lazy-linux-x86_64\n")), None);
    }

    #[test]
    fn version_needs_a_tag() {
        // Fails while parsing, before any network or file access.
        for args in [&["--version"][..], &["--version", "--check"]] {
            let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            let err = run(&args).err().unwrap();
            assert!(err.starts_with("--version needs a tag"), "{err}");
        }
    }
}
