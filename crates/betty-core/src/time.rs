//! The date and time in UTC, without a date crate. Used for the session log and the prompt's date line.

use std::time::{SystemTime, UNIX_EPOCH};

/// The current UTC date and time as `YYYY-MM-DD` and `YYYYMMDD-HHMMSS`.
pub fn utc_now() -> (String, String) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    utc_from_unix(secs)
}

/// A Unix time in seconds as `YYYY-MM-DD` and `YYYYMMDD-HHMMSS`, in UTC.
pub fn utc_from_unix(secs: u64) -> (String, String) {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Days since 1970-01-01 to a calendar date: the well-known "civil from days" method (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    let (h, mi, s) = (rem / 3600, rem % 3600 / 60, rem % 60);
    (
        format!("{y:04}-{m:02}-{d:02}"),
        format!("{y:04}{m:02}{d:02}-{h:02}{mi:02}{s:02}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_dates() {
        assert_eq!(utc_from_unix(0).0, "1970-01-01");
        assert_eq!(utc_from_unix(951_782_400).0, "2000-02-29");
        assert_eq!(
            utc_from_unix(1_797_738_481),
            ("2026-12-20".into(), "20261220-034801".into())
        );
    }
}
