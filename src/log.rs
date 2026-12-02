//! Timestamped lines on stderr (the daemon's stderr is its log file).

use std::time::{SystemTime, UNIX_EPOCH};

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
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}

macro_rules! log {
    ($($arg:tt)*) => {
        eprintln!("{} {}", $crate::log::now_utc(), format_args!($($arg)*))
    };
}
pub(crate) use log;

#[cfg(test)]
mod tests {
    #[test]
    fn format_shape() {
        let s = super::now_utc();
        assert_eq!(s.len(), 19);
        assert_eq!(&s[4..5], "-");
        assert_eq!(&s[13..14], ":");
    }
}
