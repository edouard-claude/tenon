use super::{print_json, read_definition_bytes};
use clap::Subcommand;
use std::path::{Path, PathBuf};
use tenon_core::ScheduleId;
use tenon_runtime::config::ConfigRevision;
use tenon_store::{
    Store,
    schedules::{FireInstant, ScheduleDefinition, ScheduleStoreError, Timestamp},
};

#[derive(Subcommand)]
pub(super) enum ScheduleCommand {
    /// Inspect the elapsed UTC ranges fenced when a snapshot was restored.
    RestoreHistory {
        #[arg(long)]
        after: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: u8,
    },
    /// Register a schedule for the authenticated local owner.
    Create {
        path: PathBuf,
    },
    /// Replace the schedule from a document, effective from now.
    Update {
        id: ScheduleId,
        path: PathBuf,
        #[arg(long)]
        if_match: String,
    },
    Show {
        id: ScheduleId,
    },
    List {
        #[arg(long)]
        after: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: u8,
    },
    Enable {
        id: ScheduleId,
        #[arg(long)]
        if_match: String,
    },
    Disable {
        id: ScheduleId,
        #[arg(long)]
        if_match: String,
    },
    /// Inspect the next bounded batch of timing decisions without advancing the cursor.
    Preview {
        id: ScheduleId,
        #[arg(long, value_parser = tenon_store::schedules::parse_rfc3339)]
        at: Option<FireInstant>,
    },
    /// Claim one due batch and admit eligible runs atomically.
    Tick {
        id: ScheduleId,
        /// Also advance each newly admitted run to a gate or terminal state.
        #[arg(long)]
        execute: bool,
    },
    /// Read committed UTC fire dispositions following an exclusive instant.
    Fires {
        id: ScheduleId,
        #[arg(long, value_parser = tenon_store::schedules::parse_rfc3339)]
        after: Option<FireInstant>,
        #[arg(long, default_value_t = 50)]
        limit: u8,
    },
}

fn failure(e: ScheduleStoreError) -> (u8, String) {
    let code = match e {
        ScheduleStoreError::Unavailable
        | ScheduleStoreError::Sql(_)
        | ScheduleStoreError::Inconsistent
        | ScheduleStoreError::Journal(_) => 4,
        _ => 2,
    };
    (code, e.to_string())
}

pub(super) fn execute(
    command: ScheduleCommand,
    home: &Path,
    config: Option<&ConfigRevision>,
) -> Result<(), (u8, String)> {
    let mut store = Store::open(home).map_err(|e| (4, e.to_string()))?;
    let now = Timestamp::now();
    match command {
        ScheduleCommand::RestoreHistory { after, limit } => print_json(
            &store
                .restored_schedule_cursors(after.as_deref(), limit)
                .map_err(|e| (4, e.to_string()))?,
        ),
        ScheduleCommand::Create { path } => {
            let definition =
                ScheduleDefinition::parse(&read_definition_bytes(&path)?).map_err(failure)?;
            let principal = store.owner_id().map_err(|e| (4, e.to_string()))?;
            print_json(
                &store
                    .create_schedule(&definition, &principal, now)
                    .map_err(failure)?,
            )
        }
        ScheduleCommand::Update { id, path, if_match } => {
            let definition =
                ScheduleDefinition::parse(&read_definition_bytes(&path)?).map_err(failure)?;
            print_json(
                &store
                    .replace_schedule(&id, &if_match, &definition, now)
                    .map_err(failure)?,
            )
        }
        ScheduleCommand::List { after, limit } => {
            print_json(&store.schedules(after.as_deref(), limit).map_err(failure)?)
        }
        ScheduleCommand::Show { id } => print_json(&store.schedule(&id).map_err(failure)?),
        ScheduleCommand::Enable { id, if_match } => toggle(&mut store, &id, &if_match, true, now),
        ScheduleCommand::Disable { id, if_match } => toggle(&mut store, &id, &if_match, false, now),
        ScheduleCommand::Preview { id, at } => print_json(
            &store
                .preview_schedule(&id, at.unwrap_or(now.into()))
                .map_err(failure)?,
        ),
        ScheduleCommand::Tick { id, execute } => {
            let tick = store
                .tick_local_schedule_pinned(&id, now, config.map(ConfigRevision::revision))
                .map_err(failure)?;
            if !execute {
                return print_json(&tick);
            }
            let mut runs = Vec::new();
            for id in tick.fires.iter().filter_map(|f| f.run_id.as_ref()) {
                match tenon_runtime::workflow::advance_with_config(&mut store, id, None, config) {
                    Ok(result) => runs.push(result),
                    Err(error) => {
                        runs.push(serde_json::json!({"run_id":id,"error":error.to_string()}))
                    }
                }
            }
            print_json(&serde_json::json!({"tick":tick,"runs":runs}))
        }
        ScheduleCommand::Fires { id, after, limit } => {
            print_json(&store.schedule_fires(&id, after, limit).map_err(failure)?)
        }
    }
}

fn toggle(
    store: &mut Store,
    id: &ScheduleId,
    expected: &str,
    enabled: bool,
    now: Timestamp,
) -> Result<(), (u8, String)> {
    let mut definition = store.schedule(id).map_err(failure)?.definition;
    definition.enabled = enabled;
    print_json(
        &store
            .replace_schedule(id, expected, &definition, now)
            .map_err(failure)?,
    )
}
