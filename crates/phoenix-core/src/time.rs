//! Shared Unix-epoch timestamp utilities.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Current Unix timestamp in milliseconds.
///
/// Returns `0` when the system clock is before the Unix epoch, and saturates at
/// [`i64::MAX`] if the elapsed milliseconds exceed `i64::MAX`.
pub fn now_ms() -> i64 {
    system_time_to_ms(SystemTime::now())
}

fn system_time_to_ms(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map(duration_to_ms)
        .unwrap_or(0)
}

fn duration_to_ms(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

/// UTC calendar day key (`YYYY-MM-DD`) for `ms` since the Unix epoch.
pub fn utc_day_key(ms: i64) -> String {
    let dt =
        chrono::DateTime::from_timestamp_millis(ms.max(0)).unwrap_or(chrono::DateTime::UNIX_EPOCH);
    dt.format("%Y-%m-%d").to_string()
}

/// Lexicographically sortable UTC timestamp (`YYYYMMDD-HHMMSS-mmm`) suitable for filenames.
pub fn format_utc_compact(ms: i64) -> String {
    let dt =
        chrono::DateTime::from_timestamp_millis(ms.max(0)).unwrap_or(chrono::DateTime::UNIX_EPOCH);
    dt.format("%Y%m%d-%H%M%S-%3f").to_string()
}

/// Human-readable UTC timestamp (`YYYY-MM-DD HH:MM UTC`) for UI and CLI tables.
pub fn format_utc_display(ms: i64) -> String {
    let dt =
        chrono::DateTime::from_timestamp_millis(ms.max(0)).unwrap_or(chrono::DateTime::UNIX_EPOCH);
    dt.format("%Y-%m-%d %H:%M UTC").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_ms_is_positive() {
        // Any wall clock after 2020-01-01T00:00:00Z is > 1_577_836_800_000 ms.
        assert!(now_ms() > 1_577_836_800_000);
    }

    #[test]
    fn pre_epoch_returns_zero() {
        let before = UNIX_EPOCH - Duration::from_secs(60);
        assert_eq!(system_time_to_ms(before), 0);
    }

    #[test]
    fn epoch_and_normal_durations_convert_exact() {
        assert_eq!(system_time_to_ms(UNIX_EPOCH), 0);
        assert_eq!(
            system_time_to_ms(UNIX_EPOCH + Duration::from_millis(1_700_000_000_123)),
            1_700_000_000_123
        );
        assert_eq!(
            duration_to_ms(Duration::from_millis(i64::MAX as u64)),
            i64::MAX
        );
    }

    #[test]
    fn overflowing_duration_saturates_to_i64_max() {
        let over_max = Duration::from_millis((i64::MAX as u64) + 1);
        assert_eq!(duration_to_ms(over_max), i64::MAX);
        assert_eq!(duration_to_ms(Duration::MAX), i64::MAX);
    }
}
