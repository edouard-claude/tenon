//! Read a bounded event window without loading event bodies, inputs, messages or approval reasons.
use super::{Error, Store};
use rusqlite::params;
use tenon_core::{Counter, EffectId, RunId};
use tenon_protocol::RunState;

pub struct MetricEvent {
    pub seq: Counter,
    pub generation: Counter,
    pub at: String,
    pub state: Option<RunState>,
    pub cancellation_requested: bool,
    pub effect: Option<EffectId>,
    pub provider_receipt: Option<String>,
}

impl Store {
    pub fn metric_events(
        &self,
        run: &RunId,
        after: Counter,
        limit: u16,
    ) -> Result<Vec<MetricEvent>, Error> {
        if !(1..=101).contains(&limit) {
            return Err(Error::Invalid);
        }
        let mut sql=self.connection.prepare_cached(
            "SELECT json_extract(envelope,'$.seq'),json_extract(envelope,'$.generation'),
                    substr(json_extract(envelope,'$.at'),1,48),
                    CASE WHEN json_extract(envelope,'$.kind')='run.transition' THEN json_extract(envelope,'$.data.to') END,
                    COALESCE(json_extract(envelope,'$.kind')='run.transition' AND json_extract(envelope,'$.data.reason')='cancel_requested',0),
                    json_extract(envelope,'$.effect_id'),
                    CASE WHEN json_extract(envelope,'$.kind')='effect.transition'
                        AND json_extract(envelope,'$.data.reason') IN ('provider_completed','provider_tool_calls','provider_failure')
                        THEN json_extract(envelope,'$.data.receipt_ref') END
               FROM events WHERE run_id=?1 AND seq>?2 ORDER BY seq LIMIT ?3"
        )?;
        let mut rows = sql.query(params![
            run.as_str(),
            after.get().to_be_bytes().as_slice(),
            limit
        ])?;
        let mut events = Vec::with_capacity(usize::from(limit));
        while let Some(row) = rows.next()? {
            let state: Option<String> = row.get(3)?;
            let effect: Option<String> = row.get(5)?;
            events.push(MetricEvent {
                seq: Counter::try_from(row.get::<_, String>(0)?).map_err(|_| Error::Invalid)?,
                generation: Counter::try_from(row.get::<_, String>(1)?)
                    .map_err(|_| Error::Invalid)?,
                at: row.get(2)?,
                state: state
                    .map(|state| serde_json::from_value(serde_json::Value::String(state)))
                    .transpose()?,
                cancellation_requested: row.get(4)?,
                effect: effect
                    .map(|s| s.parse().map_err(|_| Error::Invalid))
                    .transpose()?,
                provider_receipt: row.get(6)?,
            });
        }
        Ok(events)
    }
}
