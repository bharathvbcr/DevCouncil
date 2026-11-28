//! UTC calendar arithmetic for the log file names and line stamps.
//!
//! Hand-rolled (proleptic Gregorian, Howard Hinnant's `civil_from_days`)
//! because the workspace carries no date crate and a log writer is not worth
//! one. Every function takes the instant it formats; none reads the clock, so
//! the day-rotation tests drive them with a chosen time.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The wall clock the writer reads. A function pointer so a test injects one.
pub(crate) type Clock = fn() -> SystemTime;

pub(crate) fn system_now() -> SystemTime {
    SystemTime::now()
}

/// Seconds since the epoch, negative before it.
fn epoch_secs(time: SystemTime) -> (i64, u32) {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => (after.as_secs() as i64, after.subsec_millis()),
        Err(before) => {
            let before = before.duration();
            let whole = before.as_secs() as i64;
            if before.subsec_nanos() == 0 {
                (-whole, 0)
            } else {
                (-whole - 1, 1000 - before.subsec_millis() - 1)
            }
        }
    }
}

/// `(year, month, day, hour, minute, second)` in UTC.
pub(crate) fn civil(time: SystemTime) -> (i64, u32, u32, u32, u32, u32) {
    let (secs, _) = epoch_secs(time);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400) as u32;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day, rem / 3600, rem % 3600 / 60, rem % 60)
}

/// The UTC calendar day as a number that orders by date.
pub(crate) fn utc_day(time: SystemTime) -> i64 {
    epoch_secs(time).0.div_euclid(86_400)
}

/// `2026-11-28T10:00:00.123Z`, the stamp every event line starts with.
pub(crate) fn iso_millis(time: SystemTime) -> String {
    let (y, mo, d, h, mi, s) = civil(time);
    let (_, ms) = epoch_secs(time);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{ms:03}Z")
}

/// `2026-11-28T10:00:00Z`, for the session markers and `devmap logs`.
pub(crate) fn iso_seconds(time: SystemTime) -> String {
    let (y, mo, d, h, mi, s) = civil(time);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// `2026-11-28T100000Z`, the archive name's stamp (no `:` for Windows).
pub(crate) fn archive_stamp(time: SystemTime) -> String {
    let (y, mo, d, h, mi, s) = civil(time);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}{mi:02}{s:02}Z")
}

/// Whether `stamp` has the exact shape [`archive_stamp`] writes.
pub(crate) fn is_archive_stamp(stamp: &str) -> bool {
    let bytes = stamp.as_bytes();
    if bytes.len() != 18 {
        return false;
    }
    bytes.iter().enumerate().all(|(index, byte)| match index {
        4 | 7 => *byte == b'-',
        10 => *byte == b'T',
        17 => *byte == b'Z',
        _ => byte.is_ascii_digit(),
    })
}

/// A fixed instant for tests: seconds after the epoch.
#[cfg(test)]
pub(crate) fn at(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}

/// How long before `now` an instant lies; zero when it is in the future.
pub(crate) fn age(now: SystemTime, then: SystemTime) -> Duration {
    now.duration_since(then).unwrap_or_default()
}
