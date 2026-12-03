#![forbid(unsafe_code)]

use clap::{Parser, Subcommand};
use std::{path::PathBuf, process::ExitCode};
use tenon_core::RunId;
use tenon_store::Store;

#[derive(Parser)]
#[command(version)]
struct Cli {
    #[arg(long, env = "TENON_HOME", global = true, default_value = ".tenon")]
    home: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Initialize the local journal.
    Init,
    /// Write a verified SQLite snapshot to a new file.
    Backup { destination: PathBuf },
    /// Restore a verified snapshot into a fresh home.
    Restore { snapshot: PathBuf },
    /// Fence abandoned attempts and classify outstanding effects after runtime loss.
    Recover,
    /// Show the current projection of one run as JSON.
    Inspect { run: RunId },
    /// Check the local journal against its run projections.
    Doctor,
    /// Validate an execution contract before publication.
    Contract {
        #[command(subcommand)]
        command: ContractCommand,
    },
    /// Check the shape and static topology of a workflow.
    Workflow {
        #[command(subcommand)]
        command: WorkflowCommand,
    },
    /// Read a bounded page of committed run events as JSON Lines.
    Replay {
        run: RunId,
        #[arg(long, default_value = "0")]
        after: String,
    },
}

#[derive(Subcommand)]
enum ContractCommand {
    Validate { path: PathBuf },
}

#[derive(Subcommand)]
enum WorkflowCommand {
    Validate { path: PathBuf },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match execute(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err((code, error)) => {
            eprintln!("{error}");
            ExitCode::from(code)
        }
    }
}

fn execute(cli: Cli) -> Result<(), (u8, String)> {
    let open = || Store::open(&cli.home).map_err(|error| (4, error.to_string()));
    match cli.command {
        Command::Init => {
            open()?;
        }
        Command::Backup { destination } => {
            if !cli.home.join("tenon.sqlite").is_file() {
                return Err((4, "no Tenon database in the selected home".into()));
            }
            open()?
                .backup(&destination)
                .map_err(|error| (4, error.to_string()))?;
        }
        Command::Restore { snapshot } => {
            Store::restore(&snapshot, &cli.home).map_err(|error| (4, error.to_string()))?
        }
        Command::Recover => {
            let report = open()?
                .recover_now()
                .map_err(|error| (4, error.to_string()))?;
            println!(
                "{}",
                serde_json::to_string(&report).map_err(|error| (1, error.to_string()))?
            );
            if report.quarantined != 0 {
                return Err((5, "quarantined runs require reconciliation".to_owned()));
            }
        }
        Command::Inspect { run } => {
            let state = open()?
                .run_projection(&run)
                .map_err(|error| (4, error.to_string()))?;
            if state.state.is_none() {
                return Err((2, "unknown run".to_owned()));
            }
            println!(
                "{}",
                serde_json::json!({"id":run, "state":state.state, "last_seq":state.last_seq,
                "generation":state.generation, "cancel_requested":state.cancel_requested, "attempt_active":state.attempt_active})
            );
        }
        Command::Doctor => open()?
            .verify_projections()
            .map_err(|error| (4, error.to_string()))?,
        Command::Contract {
            command: ContractCommand::Validate { path },
        } => {
            let definition = read_definition(&path)?;
            tenon_kernel::contract::validate(&definition).map_err(|e| (2, e.to_string()))?;
            println!("{}", serde_json::json!({"valid":true}));
        }
        Command::Workflow {
            command: WorkflowCommand::Validate { path },
        } => {
            let workflow = read_definition(&path)?;
            let order =
                tenon_kernel::workflow::order(&workflow).map_err(|error| (2, error.to_string()))?;
            println!(
                "{}",
                serde_json::to_string(&order).map_err(|error| (1, error.to_string()))?
            );
        }
        Command::Replay { run, after } => {
            let cursor = after
                .try_into()
                .map_err(|reason: &str| (2, reason.to_owned()))?;
            let events = open()?
                .events_after(&run, cursor, 1000)
                .map_err(|error| (4, error.to_string()))?;
            for event in events {
                println!(
                    "{}",
                    serde_json::to_string(&event).map_err(|error| (1, error.to_string()))?
                );
            }
        }
    }
    Ok(())
}

fn read_definition<T: serde::de::DeserializeOwned>(
    path: &std::path::Path,
) -> Result<T, (u8, String)> {
    use std::io::Read;
    const MAX_BYTES: usize = 4 * 1024 * 1024;
    let file = std::fs::File::open(path).map_err(|error| (4, error.to_string()))?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| (4, error.to_string()))?;
    if bytes.len() > MAX_BYTES {
        return Err((2, "definition exceeds 4 MiB".to_owned()));
    }
    serde_json::from_slice(&bytes).map_err(|error| (2, error.to_string()))
}
