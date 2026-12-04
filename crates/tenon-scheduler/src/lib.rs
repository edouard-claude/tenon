#![forbid(unsafe_code)]

mod cron;
pub use cron::Cron;
pub use jiff::Timestamp;
use jiff::{
    SignedDuration,
    tz::{Offset, TimeZone, TimeZoneDatabase},
};
use serde::{Deserialize, Serialize};
use std::{cmp::Ordering, fmt, sync::LazyLock};
use thiserror::Error;

pub const MAX_LOOKBACK_SECONDS: u32 = 7 * 24 * 60 * 60;
const PAGE_HOURS: i64 = 24;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ScheduleError {
    #[error("invalid five-field cron {0}")]
    Cron(&'static str),
    #[error("unknown IANA timezone")]
    Timezone,
    #[error("invalid RFC3339 one-shot instant")]
    Instant,
    #[error("lookback must be between zero and seven days")]
    Lookback,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum TriggerDefinition {
    Once { at: String },
    Recurring { cron: String, timezone: String },
}

#[derive(Debug, Clone)]
pub enum Trigger {
    Once(FireInstant),
    Recurring { cron: Cron, zone: TimeZone },
}

/// A scheduled instant as written in RFC 3339. Unlike a POSIX timestamp it can name the
/// leap second :60, which sorts after every instant of second :59 and before the next
/// minute. Existing stores hold such identities, so they must survive a round trip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FireInstant {
    // A leap second keeps its fraction on the preceding second :59.
    at: Timestamp,
    leap: bool,
}

impl FireInstant {
    fn floor_second(self) -> i64 {
        self.at.as_second() - i64::from(self.at.subsec_nanosecond() < 0)
    }

    pub fn is_leap_second(self) -> bool {
        self.leap
    }

    /// First POSIX clock reading at or after this instant. A POSIX clock never shows :60,
    /// so a leap second becomes due when the following minute starts.
    pub fn timestamp(self) -> Timestamp {
        if self.leap {
            Timestamp::from_second(self.floor_second() + 1).unwrap_or(Timestamp::MAX)
        } else {
            self.at
        }
    }

    // Smallest instant whose POSIX reading is `at`: the start of a leap second
    // inserted just before a whole second.
    fn earliest_due_at(at: Timestamp) -> Self {
        let previous = at.checked_sub(SignedDuration::from_secs(1));
        match previous {
            Ok(previous) if at.subsec_nanosecond() == 0 => Self {
                at: previous,
                leap: true,
            },
            _ => Self::from(at),
        }
    }

    /// Ordered SQLite identity. Preserves the `+00:00` offset and the groups of three
    /// fractional digits written by existing databases.
    pub fn key(self) -> String {
        let nanos = self.at.subsec_nanosecond();
        let precision = if nanos == 0 {
            0
        } else if nanos % 1_000_000 == 0 {
            3
        } else if nanos % 1_000 == 0 {
            6
        } else {
            9
        };
        let utc = self.at.display_with_offset(Offset::UTC);
        let mut key = format!("{utc:.precision$}");
        if self.leap {
            let seconds = key.find('T').map_or(0, |t| t + 7);
            key.replace_range(seconds..seconds + 2, "60");
        }
        key
    }
}

impl From<Timestamp> for FireInstant {
    fn from(at: Timestamp) -> Self {
        Self { at, leap: false }
    }
}

impl PartialEq<Timestamp> for FireInstant {
    fn eq(&self, other: &Timestamp) -> bool {
        *self == Self::from(*other)
    }
}

impl Ord for FireInstant {
    fn cmp(&self, other: &Self) -> Ordering {
        self.floor_second()
            .cmp(&other.floor_second())
            .then(self.leap.cmp(&other.leap))
            .then(self.at.cmp(&other.at))
    }
}

impl PartialOrd for FireInstant {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for FireInstant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let key = self.key();
        write!(f, "{}Z", key.strip_suffix("+00:00").unwrap_or(&key))
    }
}

impl Serialize for FireInstant {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl std::str::FromStr for FireInstant {
    type Err = ScheduleError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        parse_rfc3339(value)
    }
}

/// Parse an RFC 3339 date-time with an explicit offset. Jiff also accepts Temporal syntax,
/// so check the wire grammar first. Digits below nanosecond precision are truncated.
pub fn parse_rfc3339(value: &str) -> Result<FireInstant, ScheduleError> {
    let bytes = value.as_bytes();
    if bytes.len() < 20
        || !bytes[..19].iter().enumerate().all(|(i, b)| match i {
            4 | 7 => *b == b'-',
            10 => matches!(*b, b'T' | b't' | b' '),
            13 | 16 => *b == b':',
            _ => b.is_ascii_digit(),
        })
    {
        return Err(ScheduleError::Instant);
    }
    let rest = &bytes[19..];
    let fraction = if rest.first() == Some(&b'.') {
        let digits = rest[1..].iter().take_while(|b| b.is_ascii_digit()).count();
        if digits == 0 {
            return Err(ScheduleError::Instant);
        }
        digits + 1
    } else {
        0
    };
    match &rest[fraction..] {
        [b'Z' | b'z'] => {}
        [b'+' | b'-', a, b, b':', c, d]
            if [a, b, c, d].into_iter().all(u8::is_ascii_digit)
                && (*a < b'2' || (*a == b'2' && *b <= b'3'))
                && *c <= b'5' => {}
        _ => return Err(ScheduleError::Instant),
    }
    // The grammar above only admits ASCII, so byte offsets are character offsets.
    let leap = &bytes[17..19] == b"60";
    let mut instant = value.to_owned();
    if fraction > 10 {
        instant.replace_range(29..19 + fraction, "");
    }
    if leap {
        instant.replace_range(17..19, "59");
    }
    let at = instant.parse().map_err(|_| ScheduleError::Instant)?;
    Ok(FireInstant { at, leap })
}

impl TryFrom<TriggerDefinition> for Trigger {
    type Error = ScheduleError;
    fn try_from(definition: TriggerDefinition) -> Result<Self, Self::Error> {
        match definition {
            TriggerDefinition::Once { at } => Ok(Self::Once(parse_rfc3339(&at)?)),
            TriggerDefinition::Recurring { cron, timezone } => {
                static BUNDLED: LazyLock<TimeZoneDatabase> =
                    LazyLock::new(TimeZoneDatabase::bundled);
                let zone = BUNDLED
                    .get(&timezone)
                    .map_err(|_| ScheduleError::Timezone)?;
                if zone.is_unknown() {
                    return Err(ScheduleError::Timezone);
                }
                Ok(Self::Recurring {
                    cron: cron.parse()?,
                    zone,
                })
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Misfire {
    Skip,
    Latest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    Admit,
    Misfire,
    Overlap,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Fire {
    pub scheduled_utc: FireInstant,
    pub disposition: Disposition,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Plan {
    /// Exclusive cursor for the next call. Persist with the batch of decisions.
    pub through: FireInstant,
    pub fires: Vec<Fire>,
}

pub struct Schedule {
    trigger: Trigger,
    misfire: Misfire,
    lookback_seconds: u32,
}

impl Schedule {
    pub fn new(
        trigger: Trigger,
        misfire: Misfire,
        lookback_seconds: u32,
    ) -> Result<Self, ScheduleError> {
        if lookback_seconds > MAX_LOOKBACK_SECONDS {
            return Err(ScheduleError::Lookback);
        }
        Ok(Self {
            trigger,
            misfire,
            lookback_seconds,
        })
    }

    /// Plan (cursor, now] with a minute poll interval. A slot less than one poll interval
    /// late is current. Latest coalesces older slots within the inclusive lookback window.
    /// A clock rewind preserves the cursor. A disabled tick advances it without claims.
    ///
    /// A large forward jump processes at most one UTC day per call. Drain pages against the
    /// same observed now. The owner must atomically recheck the revision, cursor, overlap
    /// and authority when persisting each claim and its disposition or admitted run.
    pub fn plan(
        &self,
        cursor: impl Into<FireInstant>,
        now: impl Into<FireInstant>,
        enabled: bool,
        previous_active: bool,
    ) -> Plan {
        let (cursor, now) = (cursor.into(), now.into());
        if now <= cursor || !enabled {
            return Plan {
                through: cursor.max(now),
                fires: Vec::new(),
            };
        }
        let clock = now.timestamp();
        let through = cursor
            .timestamp()
            .checked_add(SignedDuration::from_hours(PAGE_HOURS))
            .map_or(now, |page| FireInstant::from(page).min(now));
        let current_window = SignedDuration::from_mins(1);
        let lookback = SignedDuration::from_secs(i64::from(self.lookback_seconds));
        let window = match self.misfire {
            Misfire::Skip => current_window,
            Misfire::Latest => lookback.max(current_window),
        };
        let oldest =
            FireInstant::earliest_due_at(clock.checked_sub(window).unwrap_or(Timestamp::MIN))
                .max(cursor);
        // Only the globally latest eligible slot may launch, including when processing old pages.
        let latest = if through >= oldest {
            self.trigger.latest(oldest, now)
        } else {
            None
        };
        let selected = latest.filter(|slot| {
            let late = clock.duration_since(slot.timestamp());
            *slot > cursor
                && (late < current_window || (self.misfire == Misfire::Latest && late <= lookback))
        });
        let mut fires = Vec::new();
        self.trigger.visit(cursor, through, |slot| {
            if slot > cursor {
                let disposition = if Some(slot) != selected {
                    Disposition::Misfire
                } else if previous_active {
                    Disposition::Overlap
                } else {
                    Disposition::Admit
                };
                fires.push(Fire {
                    scheduled_utc: slot,
                    disposition,
                });
            }
        });
        Plan { through, fires }
    }
}

impl Trigger {
    // Visit UTC minute buckets. Checking both ends also covers historical IANA offsets
    // containing seconds and a transition inside a bucket.
    fn visit(&self, start: FireInstant, end: FireInstant, mut emit: impl FnMut(FireInstant)) {
        match self {
            Self::Once(at) => {
                if start <= *at && *at <= end {
                    emit(*at);
                }
            }
            Self::Recurring { cron, zone } => {
                // A boundary bucket can begin before Timestamp::MIN or end after Timestamp::MAX.
                let mut bucket = start.floor_second().div_euclid(60) * 60;
                while bucket <= end.floor_second() {
                    let first = Timestamp::from_second(bucket).unwrap_or(Timestamp::MIN);
                    let last = Timestamp::from_second(bucket + 59).unwrap_or(Timestamp::MAX);
                    let mut previous = None;
                    let mut offsets = [first, last].map(|instant| {
                        let offset = zone.to_offset(instant).seconds();
                        (-offset).rem_euclid(60)
                    });
                    offsets.sort_unstable();
                    for offset in offsets {
                        let Ok(second) = Timestamp::from_second(bucket + i64::from(offset)) else {
                            continue;
                        };
                        let slot = FireInstant::from(second);
                        if Some(slot) != previous
                            && start <= slot
                            && slot <= end
                            && cron.matches(zone.to_datetime(second))
                        {
                            emit(slot);
                        }
                        previous = Some(slot);
                    }
                    bucket += 60;
                }
            }
        }
    }

    fn latest(&self, start: FireInstant, end: FireInstant) -> Option<FireInstant> {
        let mut last = None;
        self.visit(start, end, |at| last = Some(at));
        last
    }
}

#[cfg(test)]
mod tests;
