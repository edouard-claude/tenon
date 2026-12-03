use super::{print_json, read_definition_bytes};
use clap::Subcommand;
use std::path::{Path, PathBuf};
use tenon_store::{
    Store,
    definitions::{DefinitionError, Layout, WorkflowDefinition},
};

#[derive(Subcommand)]
pub(super) enum WorkflowCommand {
    /// Admit and advance the exact published workflow revision.
    Run {
        id: String,
        #[arg(long)]
        revision: String,
        #[arg(long)]
        workspace: tenon_core::WorkspaceId,
        #[arg(long, default_value = "{}")]
        inputs: String,
    },
    /// Inspect a node's frozen bindings, gate prompt and committed output.
    Inspect {
        run: tenon_core::RunId,
        node: String,
    },
    /// Resume a manually admitted or scheduled workflow from its durable journal.
    Advance { run: tenon_core::RunId },
    /// Decide one waiting DAG gate for the displayed generation and node ordinal.
    Gate {
        run: tenon_core::RunId,
        node: String,
        decision: GateAction,
        #[arg(long)]
        generation: String,
        #[arg(long)]
        ordinal: u8,
    },

    /// Validate a definition and show its static topological order.
    Validate { path: PathBuf },
    /// Publish a definition. Replacing the current revision requires --if-match.
    Import {
        path: PathBuf,
        #[arg(long)]
        if_match: Option<String>,
    },
    /// List published workflows in stable name order.
    List {
        #[arg(long)]
        after: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: u8,
    },
    /// Show a workflow snapshot, optionally at a pinned revision.
    Show {
        id: String,
        #[arg(long)]
        revision: Option<String>,
    },
    /// Write the workflow definition to stdout for reimport.
    Export {
        id: String,
        #[arg(long)]
        revision: Option<String>,
    },
    /// Read or replace the visual positions of a workflow's nodes.
    Layout {
        #[command(subcommand)]
        command: LayoutCommand,
    },
}

#[derive(Clone, clap::ValueEnum)]
pub(super) enum GateAction {
    Grant,
    Deny,
}

pub(super) fn runtime_error(e: tenon_runtime::workflow::Error) -> (u8, String) {
    use tenon_runtime::workflow::Error;
    (
        match &e {
            Error::Denied | Error::Stale => 3,
            Error::Store(_) => 4,
            _ => 2,
        },
        e.to_string(),
    )
}

#[derive(Subcommand)]
pub(super) enum LayoutCommand {
    Show {
        id: String,
    },
    /// Replace the layout using its current revision and referenced workflow revision.
    Set {
        id: String,
        path: PathBuf,
        #[arg(long)]
        if_match: String,
    },
}

fn failure(error: DefinitionError) -> (u8, String) {
    let code = match error {
        DefinitionError::Sql(_) => 4,
        _ => 2,
    };
    (code, error.to_string())
}

fn definition(path: &Path) -> Result<WorkflowDefinition, (u8, String)> {
    WorkflowDefinition::parse(&read_definition_bytes(path)?).map_err(failure)
}

pub(super) fn execute(
    command: WorkflowCommand,
    home: &Path,
    cfg: Option<&tenon_runtime::config::ConfigRevision>,
) -> Result<(), (u8, String)> {
    let store = || Store::open(home).map_err(|error| (4, error.to_string()));
    match command {
        WorkflowCommand::Run {
            id,
            revision,
            workspace,
            inputs,
        } => {
            if inputs.len() > 1 << 20 {
                return Err((2, "workflow inputs exceed their byte limit".into()));
            }
            let inputs = tenon_protocol::json::parse_strict(inputs.as_bytes())
                .map_err(|e| (2, e.to_string()))?;
            let mut store = store()?;
            let run = tenon_runtime::workflow::admit_with_config(
                &mut store, &id, &revision, &workspace, inputs, cfg,
            )
            .map_err(runtime_error)?;
            drive(store, &run, None, cfg)
        }
        WorkflowCommand::Inspect { run, node } => print_json(
            &tenon_runtime::workflow::inspect(&store()?, &run, &node).map_err(runtime_error)?,
        ),
        WorkflowCommand::Advance { run } => drive(store()?, &run, None, cfg),
        WorkflowCommand::Gate {
            run,
            node,
            decision,
            generation,
            ordinal,
        } => {
            let decision = tenon_runtime::workflow::GateDecision {
                node: &node,
                granted: matches!(decision, GateAction::Grant),
                generation: generation.try_into().map_err(|e: &str| (2, e.to_owned()))?,
                ordinal,
            };
            drive(store()?, &run, Some(decision), cfg)
        }
        WorkflowCommand::Validate { path } => {
            let parsed = definition(&path)?;
            let order =
                tenon_kernel::workflow::order(parsed.workflow()).map_err(|e| (2, e.to_string()))?;
            print_json(&order)
        }
        WorkflowCommand::Import { path, if_match } => {
            let parsed = definition(&path)?;
            print_json(
                &store()?
                    .publish_workflow(&parsed, if_match.as_deref())
                    .map_err(failure)?,
            )
        }
        WorkflowCommand::List { after, limit } => print_json(
            &store()?
                .workflows(after.as_deref(), limit)
                .map_err(failure)?,
        ),
        WorkflowCommand::Show { id, revision } => print_json(
            &store()?
                .workflow(&id, revision.as_deref())
                .map_err(failure)?,
        ),
        WorkflowCommand::Export { id, revision } => print_json(
            &store()?
                .workflow(&id, revision.as_deref())
                .map_err(failure)?
                .definition,
        ),
        WorkflowCommand::Layout {
            command: LayoutCommand::Show { id },
        } => print_json(&store()?.workflow_layout(&id).map_err(failure)?),
        WorkflowCommand::Layout {
            command: LayoutCommand::Set { id, path, if_match },
        } => {
            let raw = tenon_protocol::json::parse_strict(&read_definition_bytes(&path)?)
                .map_err(|e| (2, e.to_string()))?;
            let layout: Layout = serde_json::from_value(raw).map_err(|e| (2, e.to_string()))?;
            print_json(
                &store()?
                    .replace_workflow_layout(&id, &if_match, layout)
                    .map_err(failure)?,
            )
        }
    }
}

fn drive(
    mut store: Store,
    run: &tenon_core::RunId,
    mut decision: Option<tenon_runtime::workflow::GateDecision<'_>>,
    cfg: Option<&tenon_runtime::config::ConfigRevision>,
) -> Result<(), (u8, String)> {
    use std::sync::{Arc, Mutex};
    // No live worker can share this CLI's exclusively owned home at entry.
    store
        .recover_abandoned_children(run)
        .map_err(|e| (e.exit_code(), e.to_string()))?;
    let db = Arc::new(Mutex::new(store));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| (4, e.to_string()))?;
    loop {
        let status = {
            let mut guard = db
                .lock()
                .map_err(|_| (4, "workflow store unavailable".into()))?;
            tenon_runtime::workflow::advance_with_config(&mut guard, run, decision.take(), cfg)
                .map_err(runtime_error)?
        };
        let Some(child) = status["pending_child"].as_str() else {
            return print_json(&status);
        };
        let child = child
            .parse()
            .map_err(|_| (4, "invalid child identity".into()))?;
        let path = cfg
            .ok_or_else(|| (3, "workflow agent profile required".into()))?
            .path()
            .to_path_buf();
        if runtime
            .block_on(tenon_runtime::worker::run_one(
                db.clone(),
                path,
                Some(child),
            ))
            .map_err(|e| (4, e.to_string()))?
            .is_none()
        {
            return print_json(&status);
        }
    }
}
