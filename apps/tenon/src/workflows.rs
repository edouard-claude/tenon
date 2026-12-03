use super::{print_json, read_definition_bytes};
use clap::Subcommand;
use std::path::{Path, PathBuf};
use tenon_store::{
    Store,
    definitions::{DefinitionError, Layout, WorkflowDefinition},
};

#[derive(Subcommand)]
pub(super) enum WorkflowCommand {
    /// Authorize the displayed verifier checkpoint for this exact candidate and generation.
    Verify {
        #[command(flatten)]
        check: VerificationArgs,
    },
    /// Supply a corrected candidate requested by the current verification report.
    Correct {
        #[command(flatten)]
        check: VerificationArgs,
        #[arg(long)]
        candidate_json: String,
    },
    /// Read the latest report and its immutable criterion evidence.
    Evidence { run: tenon_core::RunId },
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

#[derive(clap::Args)]
pub(super) struct VerificationArgs {
    run: tenon_core::RunId,
    node: String,
    #[arg(long)]
    generation: String,
    #[arg(long)]
    ordinal: u8,
    #[arg(long)]
    checkpoint: String,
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
        WorkflowCommand::Verify { check } => verify(store()?, check, None, cfg),
        WorkflowCommand::Correct {
            check,
            candidate_json,
        } => {
            if candidate_json.len() > 64 << 10 {
                return Err((2, "candidate exceeds 64 KiB".into()));
            }
            let candidate = tenon_protocol::json::parse_strict(candidate_json.as_bytes())
                .map_err(|e| (2, e.to_string()))?;
            verify(store()?, check, Some(candidate), cfg)
        }
        WorkflowCommand::Evidence { run } => print_json(
            &tenon_runtime::workflow::verify::evidence(&store()?, &run).map_err(runtime_error)?,
        ),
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
        .recover_abandoned_verifier(run)
        .map_err(|e| (4, e.to_string()))?;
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
        let children: Vec<tenon_core::RunId> =
            serde_json::from_value(status["pending_children"].clone())
                .map_err(|_| (4, "invalid pending workflow children".into()))?;
        if children.is_empty() {
            return print_json(&status);
        }
        let path = cfg
            .ok_or_else(|| (3, "workflow agent profile required".into()))?
            .path();
        // The DAG limits admissions; each worker additionally claims global capacity under the
        // store mutex. Drain every task before dropping the exclusive home owner.
        let progressed = runtime.block_on(async {
            let mut tasks = tokio::task::JoinSet::new();
            for child in children {
                tasks.spawn(tenon_runtime::worker::run_one(
                    db.clone(),
                    path.to_owned(),
                    Some(child),
                ));
            }
            let mut progressed = false;
            let mut error = None;
            while let Some(result) = tasks.join_next().await {
                match result {
                    Ok(Ok(view)) => progressed |= view.is_some(),
                    Ok(Err(e)) => error = Some(e.to_string()),
                    Err(e) => error = Some(e.to_string()),
                }
            }
            error.map_or(Ok(progressed), |e| Err((4, e)))
        })?;
        if !progressed {
            return print_json(&status);
        }
    }
}

fn verify(
    mut store: Store,
    args: VerificationArgs,
    candidate: Option<serde_json::Value>,
    cfg: Option<&tenon_runtime::config::ConfigRevision>,
) -> Result<(), (u8, String)> {
    use tenon_runtime::workflow::verify::{Check, decide};
    store
        .recover_abandoned_verifier(&args.run)
        .map_err(|e| (4, e.to_string()))?;
    decide(
        &mut store,
        Check {
            run: &args.run,
            node: &args.node,
            generation: args
                .generation
                .try_into()
                .map_err(|s: &str| (2, s.to_owned()))?,
            ordinal: args.ordinal,
            checkpoint: &args.checkpoint,
        },
        candidate,
    )
    .map_err(runtime_error)?;
    drive(store, &args.run, None, cfg)
}
