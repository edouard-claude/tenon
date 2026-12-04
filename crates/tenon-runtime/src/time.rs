//! Runtime timestamps persisted in journals, receipts and sealed effects.
use jiff::Timestamp;
use std::time::{Duration, SystemTime};

pub(crate) fn utc_millis(at: SystemTime) -> String {
    // Callers supply the system clock with at most a bounded runtime TTL.
    let instant = Timestamp::try_from(at).expect("system clock outside the RFC 3339 range");
    format!("{instant:.3}")
}

/// An expired authority has zero time left. Malformed authority is rejected.
pub(crate) fn remaining(deadline: &str, now: Timestamp) -> Option<Duration> {
    // A leap-second deadline lapses when the following second starts.
    let deadline = tenon_store::schedules::parse_rfc3339(deadline)
        .ok()?
        .timestamp();
    Some(Duration::try_from(deadline.duration_since(now)).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_timestamps_truncate_to_three_utc_fraction_digits() {
        let epoch = SystemTime::UNIX_EPOCH;
        assert_eq!(utc_millis(epoch), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            utc_millis(epoch + Duration::from_nanos(123_999_999)),
            "1970-01-01T00:00:00.123Z"
        );
    }

    #[test]
    fn authority_deadlines_preserve_offset_and_submillisecond_precision() {
        let now = Timestamp::UNIX_EPOCH;
        assert_eq!(
            remaining("1970-01-01T01:00:00.000000001+01:00", now),
            Some(Duration::from_nanos(1))
        );
        assert_eq!(
            remaining("1969-12-31T23:59:59.999999999Z", now),
            Some(Duration::ZERO)
        );
        assert_eq!(remaining("1970-01-01T00:00:00", now), None);
        assert_eq!(
            remaining("1970-01-01T00:00:60.500Z", now),
            Some(Duration::from_secs(60))
        );
    }
}
