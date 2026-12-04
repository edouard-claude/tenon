//! Bounded owner-visible run metrics derived from the original journal and immutable receipts.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tenon_core::{Counter, RunId};
use tenon_protocol::RunState;
use tenon_store::{Error, Store, telemetry::MetricEvent};

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Cursor {
    pub after: Counter,
    phase: Option<(RunState, Stamp)>,
    cancel: Option<Stamp>,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct Stamp(Counter, Option<i64>);
impl Stamp {
    fn from_event(e: &MetricEvent) -> Self {
        Self(e.seq, journal_millis(&e.at))
    }
}

fn journal_millis(stamp: &str) -> Option<i64> {
    // Historical journals could encode leap seconds. Their persisted cursor convention
    // counts :60.x as :59.x plus one second, just for the wall-clock estimate.
    let mut previous_second;
    let (stamp, adjustment) = if stamp.get(17..19) == Some("60") {
        previous_second = stamp.to_owned();
        previous_second.replace_range(17..19, "59");
        (previous_second.as_str(), 1000)
    } else {
        (stamp, 0)
    };
    let timestamp = tenon_store::schedules::parse_rfc3339(stamp)
        .ok()?
        .timestamp();
    // Floor submillisecond instants, including before the Unix epoch.
    let millis = i64::try_from(timestamp.as_nanosecond().div_euclid(1_000_000)).ok()?;
    millis.checked_add(adjustment)
}
fn span(label: &str, start: Stamp, end: Stamp, generation: Counter) -> Value {
    let elapsed = start
        .1
        .zip(end.1)
        .and_then(|(a, b)| b.checked_sub(a))
        .and_then(|v| u64::try_from(v).ok());
    json!({"metric":label,"source":"journal_wall_estimate","start_seq":start.0,"seq":end.0,"generation":generation,"milliseconds":elapsed})
}
impl Cursor {
    fn transition(&mut self, e: &MetricEvent, items: &mut Vec<Value>) {
        let Some(state) = e.state else {
            return;
        };
        let stamp = Stamp::from_event(e);
        if e.cancellation_requested {
            self.cancel.get_or_insert(stamp);
        }
        if state == RunState::Cancelled
            && let Some(start) = self.cancel.take()
        {
            items.push(span("cancellation_latency", start, stamp, e.generation));
        }
        if self.phase.as_ref().is_some_and(|(s, _)| *s == state) {
            return;
        }
        if let Some((old, start)) = self.phase.replace((state, stamp)) {
            let measure = match old {
                RunState::Queued => Some("queue_wait"),
                RunState::Running => Some("execution"),
                RunState::AwaitingApproval => Some("approval_wait"),
                RunState::BlockedUnknown => Some("reconciliation_lag"),
                _ => None,
            };
            if let Some(label) = measure {
                items.push(span(label, start, stamp, e.generation));
            }
        }
    }
}

fn tokens(raw: &Value, key: &str) -> Option<u64> {
    raw.get(key)
        .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
}
fn provider(store: &Store, e: &MetricEvent, items: &mut Vec<Value>) -> Result<(), Error> {
    let (Some(effect), Some(digest)) = (&e.effect, &e.provider_receipt) else {
        return Ok(());
    };
    let raw = store
        .read_artifact_with_limit(digest, 64 << 10)?
        .ok_or(Error::InvalidArtifact)?;
    let receipt: Value = serde_json::from_slice(&raw)?;
    if receipt["effect_id"].as_str() != Some(effect.as_str())
        || receipt["generation"] != json!(e.generation)
    {
        return Err(Error::InvalidArtifact);
    }
    // Only locally observed durations and provider token counts cross the metrics boundary.
    for (key, metric) in [
        ("first_text_delta_ms", "first_text_delta"),
        ("duration_ms", "provider_round"),
    ] {
        if let Some(ms) = receipt["provider_monotonic"][key].as_u64() {
            items.push(json!({"metric":metric,"source":"process_monotonic","seq":e.seq,"generation":e.generation,"effect_id":effect,"milliseconds":ms}));
        }
    }
    let usage = &receipt["usage"];
    let counts = tokens(usage, "prompt_tokens")
        .zip(tokens(usage, "completion_tokens"))
        .zip(tokens(usage, "total_tokens"));
    items.push(json!({"metric":"token_usage","source":"provider_receipt","seq":e.seq,"generation":e.generation,"effect_id":effect,
        "reported":counts.is_some(),"usage_unknown":receipt["usage_unknown"].as_bool(),"reserved_tokens":receipt["reserved_tokens"].as_u64(),
        "tokens":counts.map(|((p,c),t)|json!({"prompt":p.to_string(),"completion":c.to_string(),"total":t.to_string()}))}));
    Ok(())
}

pub struct Page {
    pub items: Vec<Value>,
    pub cursor: Cursor,
    pub more: bool,
}
/// A cursor carries the open journal phase across arbitrary page boundaries.
pub fn page(store: &Store, run: &RunId, mut cursor: Cursor, limit: u8) -> Result<Page, Error> {
    if !(1..=100).contains(&limit) {
        return Err(Error::Invalid);
    }
    let events = store.metric_events(run, cursor.after, u16::from(limit) + 1)?;
    let more = events.len() > usize::from(limit);
    let mut items = Vec::new();
    for e in events.into_iter().take(usize::from(limit)) {
        cursor.transition(&e, &mut items);
        provider(store, &e, &mut items)?;
        cursor.after = e.seq;
    }
    Ok(Page {
        items,
        cursor,
        more,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn event(seq: u64, second: u8, state: RunState, cancel: bool) -> MetricEvent {
        MetricEvent {
            seq: Counter::try_from(seq.to_string()).unwrap(),
            generation: Counter::default().next().unwrap(),
            at: format!("2026-06-01T12:00:{second:02}Z"),
            state: Some(state),
            cancellation_requested: cancel,
            effect: None,
            provider_receipt: None,
        }
    }
    #[test]
    fn legacy_cursor_milliseconds_floor_timestamps_before_the_epoch() {
        let mut row = event(1, 0, RunState::Running, false);
        row.at = "1970-01-01T00:59:59.999999999+01:00".into();
        assert_eq!(Stamp::from_event(&row).1, Some(-1));
    }
    #[test]
    fn historical_leap_second_estimates_match_persisted_cursors() {
        assert_eq!(
            journal_millis("2016-12-31T23:59:60.123999Z"),
            Some(1_483_228_800_123)
        );
        assert_eq!(
            journal_millis("2017-01-01T00:59:60.123999+01:00"),
            Some(1_483_228_800_123)
        );
        assert_eq!(journal_millis("2016-12-31T23:59:60.123999"), None);
    }
    #[test]
    fn wall_estimates_keep_open_phases_through_resume_and_clock_reversal() {
        let mut cursor = Cursor::default();
        let mut items = Vec::new();
        for row in [
            event(1, 2, RunState::Queued, false),
            event(2, 1, RunState::Running, false),
            event(3, 3, RunState::AwaitingApproval, false),
        ] {
            cursor.transition(&row, &mut items);
        }
        assert_eq!(items[0]["metric"], "queue_wait");
        assert!(items[0]["milliseconds"].is_null());
        let mut cursor: Cursor =
            serde_json::from_str(&serde_json::to_string(&cursor).unwrap()).unwrap();
        for row in [
            event(4, 5, RunState::Running, false),
            event(5, 6, RunState::BlockedUnknown, false),
            event(6, 7, RunState::BlockedUnknown, true),
            event(7, 10, RunState::Interrupted, false),
            event(8, 11, RunState::Cancelling, false),
            event(9, 12, RunState::Cancelled, false),
        ] {
            cursor.transition(&row, &mut items);
        }
        for (k, ms) in [
            ("approval_wait", 2000),
            ("reconciliation_lag", 4000),
            ("cancellation_latency", 5000),
        ] {
            assert_eq!(
                items.iter().find(|v| v["metric"] == k).unwrap()["milliseconds"],
                ms
            );
        }
    }
}
