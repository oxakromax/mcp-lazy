//! Timestamped log lines. A foreground daemon logs to its stderr; one that a
//! connector started in the background owns `daemon.log` (see `own_file`) so
//! it can rotate it while it runs. A failed write is never an error: the
//! daemon must outlive a full disk.

use std::borrow::Cow;
use std::fmt::Arguments;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

const ROTATE_BYTES: u64 = 5 * 1024 * 1024;
/// The longest server stderr line copied into the log.
pub const LINE_MAX: usize = 4096;

/// Size at which `daemon.log` moves to `daemon.log.1`.
pub fn rotate_bytes() -> u64 {
    std::env::var("MCP_LAZY_LOG_ROTATE_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(ROTATE_BYTES)
}

/// The rotated name of the log: `daemon.log.1`.
pub fn rotated(path: &Path) -> PathBuf {
    path.with_extension("log.1")
}

/// `line` cut to `LINE_MAX` bytes (on a character boundary), with a marker.
pub fn cap_line(line: &str) -> Cow<'_, str> {
    if line.len() <= LINE_MAX {
        return Cow::Borrowed(line);
    }
    let mut end = LINE_MAX;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    Cow::Owned(format!("{}... [cut: {} more bytes]", &line[..end], line.len() - end))
}

struct Sink {
    file: Option<File>,
    path: PathBuf,
    written: u64,
    limit: u64,
}

impl Sink {
    fn open(path: &Path, limit: u64) -> io::Result<Sink> {
        let file = open_append(path)?;
        let written = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Sink { file: Some(file), path: path.to_path_buf(), written, limit })
    }

    fn write(&mut self, line: &str) {
        if let Some(f) = self.file.as_mut() {
            // Counted even when the write fails: the next rotation may fix it.
            let _ = f.write_all(line.as_bytes());
            self.written += line.len() as u64;
        }
        if self.file.is_none() || self.written >= self.limit {
            self.rotate();
        }
    }

    /// Close, move the log aside and start a new one. Closing first lets the
    /// rename work on Windows; if the new file cannot be opened, lines go
    /// nowhere until the next try.
    fn rotate(&mut self) {
        self.file = None;
        if self.written >= self.limit {
            let _ = fs::rename(&self.path, rotated(&self.path));
        }
        self.file = open_append(&self.path).ok();
        self.written = self.file.as_ref().and_then(|f| f.metadata().ok()).map_or(0, |m| m.len());
    }
}

fn open_append(path: &Path) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path)
}

static SINK: Mutex<Option<Sink>> = Mutex::new(None);

/// Send every later log line to `path`, rotating it at `rotate_bytes()`.
/// Without it (or if it cannot be opened) lines go to stderr.
pub fn own_file(path: &Path) {
    if let Ok(s) = Sink::open(path, rotate_bytes()) {
        *SINK.lock().unwrap_or_else(|p| p.into_inner()) = Some(s);
    }
}

#[doc(hidden)]
pub fn write_line(args: Arguments<'_>) {
    let line = format!("{} {args}\n", now_utc());
    match SINK.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
        Some(s) => s.write(&line),
        // `eprintln!` would panic on a failed write.
        None => {
            let _ = io::stderr().write_all(line.as_bytes());
        }
    }
}

/// UTC time as `YYYY-MM-DD HH:MM:SS`, without pulling in a date crate.
pub fn now_utc() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (days, rem) = ((secs / 86_400) as i64, secs % 86_400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}", rem / 3_600, rem % 3_600 / 60, rem % 60)
}

macro_rules! log {
    ($($arg:tt)*) => {
        $crate::log::write_line(format_args!($($arg)*))
    };
}
pub(crate) use log;

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mcpl-log-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn the_sink_rotates_at_the_limit() {
        let d = dir("rotate");
        let path = d.join("daemon.log");
        fs::write(&path, "old\n").unwrap();
        let mut s = Sink::open(&path, 100).unwrap();
        for i in 0..28 {
            s.write(&format!("line {i:02} xxxxxxxxxx\n"));
        }
        let (cur, old) = (fs::read_to_string(&path).unwrap(), fs::read_to_string(rotated(&path)).unwrap());
        assert!(cur.len() < 100 && old.len() >= 100, "{} {}", cur.len(), old.len());
        assert!(cur.contains("line 27"), "{cur}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn long_lines_are_cut_on_a_char_boundary() {
        assert_eq!(cap_line("short"), "short");
        let long = "é".repeat(LINE_MAX);
        let cut = cap_line(&long);
        assert!(cut.len() < LINE_MAX + 40 && cut.contains("[cut: "), "{}", cut.len());
        assert!(cut.starts_with("éé"));
    }

    // /dev/full is Linux's: every write to it fails with "no space left".
    #[cfg(target_os = "linux")]
    #[test]
    fn a_failing_stderr_does_not_panic() {
        use std::os::fd::AsRawFd;
        unsafe extern "C" {
            fn dup2(old: i32, new: i32) -> i32;
        }
        // In a child process, so the test harness keeps its own stderr.
        if std::env::var_os("MCPL_LOG_CHILD").is_some() {
            let full = File::create("/dev/full").unwrap();
            unsafe { dup2(full.as_raw_fd(), 2) };
            write_line(format_args!("hello"));
            std::process::exit(0);
        }
        let exe = std::env::current_exe().unwrap();
        let st = std::process::Command::new(exe)
            .args(["--exact", "log::tests::a_failing_stderr_does_not_panic", "--nocapture"])
            .env("MCPL_LOG_CHILD", "1")
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(st.success(), "{st}");
    }

    #[test]
    fn format_shape() {
        let s = super::now_utc();
        assert_eq!(s.len(), 19);
        assert_eq!(&s[4..5], "-");
        assert_eq!(&s[13..14], ":");
    }
}
