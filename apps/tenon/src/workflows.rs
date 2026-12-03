use super::{print_json, read_definition_bytes};
use clap::Subcommand;
use std::path::{Path, PathBuf};
use tenon_store::{
    Store,
    definitions::{DefinitionError, Layout, WorkflowDefinition},
};

#[derive(Subcommand)]
pub(super) enum WorkflowCommand {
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

pub(super) fn execute(command: WorkflowCommand, home: &Path) -> Result<(), (u8, String)> {
    let store = || Store::open(home).map_err(|error| (4, error.to_string()));
    match command {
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
