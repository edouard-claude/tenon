use crate::Error;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::LazyLock;
use tenon_kernel::Projection;
use tenon_protocol::{Event, RunState, record::Record};

static SCHEMA: LazyLock<jsonschema::Validator> = LazyLock::new(|| {
    let schema = serde_json::from_str(include_str!(
        "../../../specification/schemas/event.schema.json"
    ))
    .expect("bundled event schema is JSON");
    jsonschema::options()
        .should_validate_formats(true)
        .build(&schema)
        .expect("bundled event schema compiles")
});

#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Change {
    collection: String,
    key: String,
    value: Value,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Delta {
    version: u32,
    run_id: tenon_core::RunId,
    seq: tenon_core::Counter,
    changes: Vec<Change>,
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn projection(db: &Connection, id: &str) -> Result<Projection, Error> {
    let row: Option<String> = db
        .query_row(
            "SELECT value FROM views WHERE run_id=?1 AND collection='run' AND key=?1",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    row.map(|value| serde_json::from_str(&value))
        .transpose()
        .map(|row| row.unwrap_or_default())
        .map_err(Into::into)
}

fn change(collection: &str, key: &str, value: Value) -> Change {
    Change {
        collection: collection.into(),
        key: key.into(),
        value,
    }
}

fn derive(
    previous: Projection,
    event: &Event,
    prior_effect: Option<&Value>,
) -> Result<(Projection, Delta), Error> {
    let mut changes = Vec::new();
    let data = Value::Object(event.data.clone());
    let record = event.record()?;
    let current = if let Record::RunTransition(transition) = record {
        let current = previous
            .fold(event, &transition)
            .map_err(|_| Error::Stale)?;
        if transition.from.is_none() {
            changes.push(change("run", "admission", data.clone()));
        }
        if previous.attempt_active != current.attempt_active {
            let status = match (current.attempt_active, transition.to) {
                (true, _) => "active",
                (false, RunState::Interrupted | RunState::BlockedUnknown) => "lost",
                (false, RunState::Cancelled) => "aborted",
                _ => "completed",
            };
            changes.push(change(
                "attempt",
                &String::from(current.generation),
                json!({"state": status, "generation":current.generation}),
            ));
        }
        current
    } else {
        let dispatching = event.kind == "effect.transition"
            && matches!(
                data["to"].as_str(),
                Some("authorized" | "intent_recorded" | "dispatching")
            );
        if dispatching && (!previous.attempt_active || previous.cancel_requested) {
            return Err(Error::Stale);
        }
        if matches!(
            previous.state,
            None | Some(RunState::Succeeded | RunState::Failed | RunState::Cancelled)
        ) || previous.generation != event.generation
            || previous.last_seq.next() != Some(event.seq)
        {
            return Err(Error::Stale);
        }
        let (collection, key) = match record {
            Record::MessageFinalized(message) => ("message", message.message_id),
            Record::AttemptTransition(_) => ("attempt", String::from(event.generation)),
            Record::EffectTransition(effect) => {
                let previous_effect = prior_effect
                    .map(|value| serde_json::from_value(value.clone()))
                    .transpose()?;
                tenon_kernel::effect::validate_transition(previous_effect.as_ref(), &effect)?;
                if event
                    .effect_id
                    .as_ref()
                    .is_some_and(|id| id.as_str() != effect.effect_id)
                {
                    return Err(Error::Invalid);
                }
                ("effect", effect.effect_id)
            }
            Record::ApprovalDecision(approval) => ("approval_view", approval.approval_id),
            Record::NodeTransition(node) => ("node", node.node_id),
            Record::VerificationResult(result) => (
                "verification",
                format!(
                    "{}:{}",
                    result.candidate_ref,
                    String::from(result.correction_ordinal)
                ),
            ),
            Record::WorkspaceCheckpoint(checkpoint) => {
                ("run", format!("checkpoint:{}", checkpoint.workspace_id))
            }
            Record::RunTransition(_) => return Err(Error::Invalid),
        };
        changes.push(change(collection, &key, data));
        Projection {
            last_seq: event.seq,
            ..previous
        }
    };
    changes.push(change(
        "run",
        event.run_id.as_str(),
        serde_json::to_value(current)?,
    ));
    Ok((
        current,
        Delta {
            version: 1,
            run_id: event.run_id.clone(),
            seq: event.seq,
            changes,
        },
    ))
}

fn validate(event: &Event) -> Result<(), Error> {
    if !SCHEMA.is_valid(&serde_json::to_value(event)?) {
        return Err(Error::Invalid);
    }
    Ok(())
}

pub fn append(db: &Connection, previous: Projection, proposed: &Event) -> Result<(), Error> {
    let prior_effect: Option<Value> = if proposed.kind == "effect.transition" {
        let id = proposed
            .data
            .get("effect_id")
            .and_then(Value::as_str)
            .ok_or(Error::Invalid)?;
        db.query_row(
            "SELECT value FROM views WHERE run_id=?1 AND collection='effect' AND key=?2",
            params![proposed.run_id.as_str(), id],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .map(|json| serde_json::from_str(&json))
        .transpose()?
    } else {
        None
    };
    if proposed.kind == "run.transition"
        && matches!(
            proposed.data.get("to").and_then(Value::as_str),
            Some("succeeded" | "cancelled" | "failed" | "verifying")
        )
    {
        let unsettled: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM views WHERE run_id=?1 AND collection='effect' AND json_extract(value,'$.to') NOT IN ('succeeded','failed','unsent','denied'))",
            [proposed.run_id.as_str()], |row|row.get(0))?;
        if unsettled {
            return Err(Error::UnsettledEffects);
        }
    }
    let (_, delta) = derive(previous, proposed, prior_effect.as_ref())?;
    let bytes = serde_jcs::to_vec(&delta)?;
    let hash = digest(&bytes);
    if proposed
        .projection_delta_ref
        .as_ref()
        .is_some_and(|value| value != &hash)
    {
        return Err(Error::Invalid);
    }
    let mut event = proposed.clone();
    event.projection_delta_ref = Some(hash.clone());
    validate(&event)?;
    db.execute(
        "INSERT OR IGNORE INTO deltas(digest, bytes) VALUES (?1, ?2)",
        params![hash, bytes],
    )?;
    for change in delta.changes {
        db.execute("INSERT INTO views VALUES (?1,?2,?3,?4) ON CONFLICT(run_id,collection,key) DO UPDATE SET value=excluded.value",
        params![event.run_id.as_str(),change.collection,change.key,serde_json::to_string(&change.value)?])?;
    }
    db.execute(
        "INSERT INTO events VALUES (?1,?2,?3)",
        params![
            event.run_id.as_str(),
            event.seq.get().to_be_bytes().as_slice(),
            serde_json::to_string(&event)?
        ],
    )?;
    Ok(())
}

/// Runs against the authoritative store while holding its exclusive ownership lock.
pub fn verify(db: &Connection) -> Result<(), Error> {
    use std::collections::BTreeMap;
    let mut ids = db.prepare("SELECT run_id FROM events UNION SELECT run_id FROM views")?;
    for id in ids.query_map([], |row| row.get::<_, String>(0))? {
        let id = id?;
        let mut state = Projection::default();
        let mut expected = BTreeMap::new();
        let mut records =
            db.prepare("SELECT seq,envelope FROM events WHERE run_id=?1 ORDER BY seq")?;
        let mut rows = records.query([&id])?;
        while let Some(row) = rows.next()? {
            let event: Event = serde_json::from_str(&row.get::<_, String>(1)?)?;
            validate(&event)?;
            if event.run_id.as_str() != id
                || row.get::<_, Vec<u8>>(0)? != event.seq.get().to_be_bytes()
            {
                return Err(Error::Invalid);
            }
            let hash = event.projection_delta_ref.as_ref().ok_or(Error::Invalid)?;
            let bytes: Vec<u8> = db
                .query_row("SELECT bytes FROM deltas WHERE digest=?1", [hash], |r| {
                    r.get(0)
                })
                .optional()?
                .ok_or_else(|| Error::Delta(hash.clone()))?;
            let prior_effect = event
                .data
                .get("effect_id")
                .and_then(Value::as_str)
                .and_then(|key| expected.get(&("effect".to_string(), key.to_owned())));
            let (next, derived) = derive(state, &event, prior_effect)?;
            if digest(&bytes) != *hash || serde_jcs::to_vec(&derived)? != bytes {
                return Err(Error::Delta(hash.clone()));
            }
            let delta: Delta = serde_json::from_slice(&bytes)?;
            for change in delta.changes {
                expected.insert((change.collection, change.key), change.value);
            }
            state = next;
        }
        let mut actual = BTreeMap::new();
        let mut views = db.prepare("SELECT collection,key,value FROM views WHERE run_id=?1")?;
        let mut rows = views.query([&id])?;
        while let Some(row) = rows.next()? {
            actual.insert(
                (row.get::<_, String>(0)?, row.get::<_, String>(1)?),
                serde_json::from_str::<Value>(&row.get::<_, String>(2)?)?,
            );
        }
        if actual != expected {
            return Err(Error::ProjectionMismatch(id));
        }
    }
    Ok(())
}
