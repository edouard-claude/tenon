use super::Api;
use crate::{auth::tokens::Credential, runs::Enabled};
use axum::Router;
use serde_json::{Map, Value};
use std::time::Duration;
use tenon_mcp::{
    Limits, RunCommand, RunService as McpService, Server, ServiceError, Tool,
    http::{HostIdentity, HttpConfig, hosted_router},
};
use tenon_runtime::runs::{Authority, Role, RunService};

struct Connection {
    api: Api,
    credential: Option<Credential>,
}
impl McpService for Connection {
    async fn execute(&mut self, command: RunCommand) -> Result<Map<String, Value>, ServiceError> {
        let api = self.api.clone();
        let credential = self.credential.clone();
        self.api
            .query(move |db| {
                let scope = match credential {
                    Some(cred) => {
                        match cred.authority(&api.0.home, &api.0.principal).ok().flatten() {
                            Some(scope) => scope,
                            None => return Ok(Err(ServiceError::Denied)),
                        }
                    }
                    None => Authority {
                        principal: api.0.principal.clone(),
                        workspace: None,
                        role: Role::Operator,
                    },
                };
                let config = api.config();
                let mut service = RunService::new(db, &scope, config.as_deref());
                Ok(service.mcp_command(command))
            })
            .await
            .map_err(|_| ServiceError::Unavailable)?
    }
}
pub(super) fn routes(
    api: &Api,
    origin: &str,
    allow: Vec<Enabled>,
) -> Result<Router<Api>, (u8, String)> {
    if api.config().is_none_or(|c| c.config().agents.is_empty())
        && allow.iter().any(|t| matches!(t, Enabled::Start))
    {
        return Err((2, "MCP start requires an agent configuration".into()));
    }
    let host = api.clone();
    let binding = origin.to_string();
    hosted_router(
        HttpConfig {
            public_origin: origin.into(),
            session_ttl: Duration::from_secs(900),
            max_sessions: 64,
            max_concurrent_requests: 8,
            limits: Limits::default(),
        },
        move |identity: &HostIdentity| {
            let credential = (identity.credential != host.0.token_hash)
                .then(|| Credential::from_digest(identity.credential, &binding));
            let tools = allow.iter().filter_map(|tool| match tool {
                Enabled::Status => Some(Tool::Status),
                Enabled::Start if identity.can_write => Some(Tool::Start),
                Enabled::Cancel if identity.can_write => Some(Tool::Cancel),
                _ => None,
            });
            Server::new(
                Connection {
                    api: host.clone(),
                    credential,
                },
                tools,
                3,
                Limits::default(),
            )
        },
    )
    .map(|router| router.with_state(()))
    .map_err(|e| (2, e.to_string()))
}
