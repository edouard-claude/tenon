//! The operator CLI uses the same SDK methods for embedded and authenticated remote resources.
use clap::{Args, Subcommand, ValueEnum};
use serde_json::Value;
use std::path::{Path, PathBuf};
use tenon_runtime::config::ConfigRevision;
use tenon_sdk::{
    Client,
    management::{Resource, SessionLaunch},
    operator::Catalog,
    request_key,
};
type Result<T> = std::result::Result<T, (u8, String)>;
#[derive(Args)]
pub(super) struct Options {
    /// Connect to a running service using TENON_API_TOKEN. Otherwise open the selected local home.
    #[arg(long, global = true)]
    pub server: Option<String>,
    #[command(subcommand)]
    action: Action,
}
#[derive(Clone, ValueEnum)]
enum Group {
    Agents,
    Models,
    Contracts,
    Workflows,
    Sessions,
}
impl From<Group> for Catalog {
    fn from(g: Group) -> Self {
        match g {
            Group::Agents => Self::Agents,
            Group::Models => Self::Models,
            Group::Contracts => Self::Contracts,
            Group::Workflows => Self::Workflows,
            Group::Sessions => Self::Sessions,
        }
    }
}
#[derive(Subcommand)]
enum Action {
    /// Read a page of named resources or sessions.
    List {
        collection: Group,
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: u8,
    },
    /// Read settings or agents/NAME, models/NAME, contracts/NAME, workflows/NAME[/layout].
    Get { resource: String },
    /// Replace a resource from strict JSON, conditional on its revision or absence.
    Put {
        resource: String,
        file: PathBuf,
        #[arg(
            long,
            required_unless_present = "if_match",
            conflicts_with = "if_match"
        )]
        create: bool,
        #[arg(long)]
        if_match: Option<String>,
        #[arg(long)]
        idempotency_key: Option<String>,
    },
    /// Queue an exact workflow revision in an existing managed session.
    Run {
        name: String,
        #[arg(long)]
        session: tenon_core::SessionId,
        #[arg(long)]
        revision: String,
        #[arg(long, default_value = "{}")]
        inputs: String,
        #[arg(long)]
        idempotency_key: Option<String>,
    },
}
fn target(path: &str) -> Result<Resource> {
    match path.split('/').collect::<Vec<_>>().as_slice() {
        ["settings"] => Ok(Resource::Settings),
        ["agents", n] => Ok(Resource::Agent((*n).into())),
        ["models", n] => Ok(Resource::Model((*n).into())),
        ["contracts", n] => Ok(Resource::Contract((*n).into())),
        ["workflows", n] => Ok(Resource::Workflow((*n).into())),
        ["workflows", n, "layout"] => Ok(Resource::Layout((*n).into())),
        _ => Err((2, "unknown catalog resource path".into())),
    }
}
fn error(e: tenon_sdk::Error) -> (u8, String) {
    let code = match e {
        tenon_sdk::Error::Protocol => 2,
        tenon_sdk::Error::Service {
            status: 401 | 403, ..
        } => 3,
        tenon_sdk::Error::Service {
            status: 400 | 404 | 409 | 412 | 413 | 422 | 428,
            ..
        } => 2,
        _ => 4,
    };
    (code, e.to_string())
}
pub(super) fn execute(options: Options, home: &Path, config: Option<ConfigRevision>) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| (4, e.to_string()))?;
    runtime.block_on(async {
        let client = if let Some(origin) = options.server {
            let token = std::env::var("TENON_API_TOKEN")
                .map_err(|_| (2, "set TENON_API_TOKEN for remote administration".into()))?;
            Client::remote(&origin, &token).await
        } else {
            Client::embedded_operator(home, config)
        }
        .map_err(error)?;
        match options.action {
            Action::List {
                collection,
                cursor,
                limit,
            } => super::print_json(
                &client
                    .list_resources(collection.into(), cursor.as_deref(), limit)
                    .await
                    .map_err(error)?,
            ),
            Action::Get { resource } => {
                super::print_json(&client.resource(target(&resource)?).await.map_err(error)?)
            }
            Action::Put {
                resource,
                file,
                if_match,
                idempotency_key,
                ..
            } => {
                let bytes = super::read_definition_bytes(&file)?;
                let v = tenon_protocol::json::parse_strict(&bytes)
                    .map_err(|_| (2, "invalid resource JSON".into()))?;
                super::print_json(
                    &client
                        .put_resource(
                            target(&resource)?,
                            if_match.as_deref(),
                            &idempotency_key.unwrap_or_else(request_key),
                            v,
                        )
                        .await
                        .map_err(error)?,
                )
            }
            Action::Run {
                name,
                session,
                revision,
                inputs,
                idempotency_key,
            } => {
                if inputs.len() > 4 << 20 {
                    return Err((2, "workflow inputs exceed 4 MiB".into()));
                }
                let input = tenon_protocol::json::parse_strict(inputs.as_bytes())
                    .map_err(|_| (2, "invalid workflow inputs".into()))?;
                let Value::Object(inputs) = input else {
                    return Err((2, "workflow inputs must be an object".into()));
                };
                let handle = client
                    .start_workflow(
                        &name,
                        SessionLaunch {
                            revision,
                            session_id: session,
                            inputs,
                        },
                        &idempotency_key.unwrap_or_else(request_key),
                    )
                    .await
                    .map_err(error)?;
                super::print_json(&serde_json::json!({"run_id":handle.id}))
            }
        }
    })
}
