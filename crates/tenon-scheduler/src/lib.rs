#![forbid(unsafe_code)]

mod cron;
pub use chrono::{DateTime, Utc};
use chrono::{Duration, Offset};
use chrono_tz::Tz;
pub use cron::Cron;
use serde::{Deserialize, Serialize};
use std::str::FromStr;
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
    Once(DateTime<Utc>),
    Recurring { cron: Cron, zone: Tz },
}

impl TryFrom<TriggerDefinition> for Trigger {
    type Error = ScheduleError;
    fn try_from(definition: TriggerDefinition) -> Result<Self, Self::Error> {
        match definition {
            TriggerDefinition::Once { at } => {
                let instant =
                    DateTime::parse_from_rfc3339(&at).map_err(|_| ScheduleError::Instant)?;
                Ok(Self::Once(instant.to_utc()))
            }
            TriggerDefinition::Recurring { cron, timezone } => {
                let zone = Tz::from_str(&timezone).map_err(|_| ScheduleError::Timezone)?;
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
    pub scheduled_utc: DateTime<Utc>,
    pub disposition: Disposition,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Plan {
    /// Exclusive cursor for the next call. Persist with the batch of decisions.
    pub through: DateTime<Utc>,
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
        cursor: DateTime<Utc>,
        now: DateTime<Utc>,
        enabled: bool,
        previous_active: bool,
    ) -> Plan {
        if now <= cursor || !enabled {
            return Plan {
                through: cursor.max(now),
                fires: Vec::new(),
            };
        }
        let through = cursor
            .checked_add_signed(Duration::hours(PAGE_HOURS))
            .unwrap_or(now)
            .min(now);
        let current_window = Duration::minutes(1);
        let lookback = Duration::seconds(i64::from(self.lookback_seconds));
        let window = match self.misfire {
            Misfire::Skip => current_window,
            Misfire::Latest => lookback.max(current_window),
        };
        let oldest = now
            .checked_sub_signed(window)
            .unwrap_or(DateTime::<Utc>::MIN_UTC)
            .max(cursor);
        // Only the globally latest eligible slot may launch, including when processing old pages.
        let latest = if through >= oldest {
            self.trigger.latest(oldest, now)
        } else {
            None
        };
        let selected = latest.filter(|slot| {
            *slot > cursor
                && (now - *slot < current_window
                    || (self.misfire == Misfire::Latest && now - *slot <= lookback))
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
    fn visit(&self, start: DateTime<Utc>, end: DateTime<Utc>, mut emit: impl FnMut(DateTime<Utc>)) {
        match self {
            Self::Once(at) => {
                if start <= *at && *at <= end {
                    emit(*at);
                }
            }
            Self::Recurring { cron, zone } => {
                let Some(mut bucket) =
                    DateTime::from_timestamp(start.timestamp().div_euclid(60) * 60, 0)
                else {
                    return;
                };
                while bucket <= end {
                    let Some(last_second) = bucket.checked_add_signed(Duration::seconds(59)) else {
                        break;
                    };
                    let mut previous = None;
                    let mut offsets = [bucket, last_second].map(|instant| {
                        let offset = instant.with_timezone(zone).offset().fix().local_minus_utc();
                        (-offset).rem_euclid(60)
                    });
                    offsets.sort_unstable();
                    for offset in offsets {
                        let Some(slot) =
                            bucket.checked_add_signed(Duration::seconds(i64::from(offset)))
                        else {
                            continue;
                        };
                        if Some(slot) != previous
                            && start <= slot
                            && slot <= end
                            && cron.matches(slot.with_timezone(zone))
                        {
                            emit(slot);
                        }
                        previous = Some(slot);
                    }
                    let Some(next) = bucket.checked_add_signed(Duration::minutes(1)) else {
                        break;
                    };
                    bucket = next;
                }
            }
        }
    }

    fn latest(&self, start: DateTime<Utc>, end: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let mut last = None;
        self.visit(start, end, |at| last = Some(at));
        last
    }
}

#[cfg(test)]
mod tests;
