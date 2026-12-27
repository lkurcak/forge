//! Calendar dates as days since 1970-01-01, enough to tell how old a PR is.

use std::time::{SystemTime, UNIX_EPOCH};

pub fn today() -> i64 {
    now() / 86_400
}

/// The date of a timestamp like GitHub's `2026-10-24T03:54:25Z`.
pub fn parse(timestamp: &str) -> Option<i64> {
    let date = timestamp.get(..10)?;
    let mut parts = date.split('-').map(str::parse::<i64>);
    let (y, m, d) = (
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next()?.ok()?,
    );
    // Howard Hinnant's days_from_civil, with years starting in March.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// Seconds since 1970-01-01, by the clock.
pub fn now() -> i64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    i64::try_from(secs).unwrap_or_default()
}

/// A timestamp like GitHub's `2026-10-24T03:54:25Z` in seconds since
/// 1970-01-01.
pub fn seconds(timestamp: &str) -> Option<i64> {
    let days = parse(timestamp)?;
    let time = timestamp.get(11..19)?;
    let mut parts = time.split(':').map(str::parse::<i64>);
    let (h, m, s) = (
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next()?.ok()?,
    );
    Some(days * 86_400 + h * 3600 + m * 60 + s)
}

/// The time of day, like `10:32 UTC`, of `seconds` since 1970-01-01. Rounded
/// up, as it's one to wait for.
pub fn clock(seconds: i64) -> String {
    let minutes = seconds.div_euclid(60) + i64::from(seconds.rem_euclid(60) > 0);
    let (h, m) = (
        minutes.div_euclid(60).rem_euclid(24),
        minutes.rem_euclid(60),
    );
    format!("{h:02}:{m:02} UTC")
}

/// `YYYY-MM-DD`, the inverse of [`parse`].
pub fn format(days: i64) -> String {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        assert_eq!(parse("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse("2000-03-01"), Some(11_017));
        assert_eq!(parse("2026-10-24T03:54:25Z"), Some(20_750));
        for days in [0, 11_016, 11_017, 20_750, 20_877] {
            assert_eq!(parse(&format(days)), Some(days));
        }
        assert_eq!(parse("garbage"), None);
    }

    #[test]
    fn timestamps_in_seconds() {
        assert_eq!(seconds("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            seconds("2026-10-24T03:54:25Z"),
            Some(20_750 * 86_400 + 3 * 3600 + 54 * 60 + 25)
        );
        assert_eq!(seconds("2026-10-24"), None);
        assert_eq!(clock(20_750 * 86_400 + 3 * 3600 + 54 * 60), "03:54 UTC");
        assert_eq!(clock(20_750 * 86_400 - 1), "00:00 UTC");
    }
}
