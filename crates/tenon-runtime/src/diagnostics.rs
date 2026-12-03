use crate::config::{ConfigRevision, Model, Provider};
use serde_json::{Value, json};
use std::time::Duration;
use tenon_inference::{Endpoint, FailureClass, InferenceClient, Limits};

fn credential(model: &Model) -> Option<String> {
    model
        .secret_ref
        .as_ref()
        .and_then(|name| std::env::var(format!("TENON_SECRET_{}", name.to_ascii_uppercase())).ok())
        .filter(|s| !s.is_empty())
}
fn client(model: &Model) -> Result<InferenceClient, &'static str> {
    let kind = match model.kind {
        Provider::Mlx => Endpoint::Mlx,
        Provider::Openrouter => Endpoint::OpenRouter,
        Provider::Codex => return Err("no tested OS isolation backend selected"),
    };
    InferenceClient::new(
        kind,
        model
            .endpoint
            .as_deref()
            .ok_or("configure the provider endpoint")?,
        &model.model,
        model.tools,
        Limits {
            timeout: Duration::from_secs(5),
            ..Default::default()
        },
    )
    .map_err(|e| e.reason)
}
pub fn report(revision: Option<&ConfigRevision>) -> Value {
    let models=revision.map(|r|r.config().models.iter().map(|(id,m)|{
        let (status,action)=match client(m) {
            Err(reason)=>("unavailable",Some(reason)),
            Ok(_) if matches!(m.kind,Provider::Openrouter) && credential(m).is_none()=>("unavailable",Some("set the configured process secret")),
            Ok(_) if matches!(m.kind,Provider::Mlx) && m.secret_ref.is_some()=>("unavailable",Some("use a credential-free loopback MLX profile")),
            Ok(_)=>("configured",Some("run models probe for catalog availability")),
        };
        json!({"id":id,"kind":m.kind,"model":m.model,"status":status,"action":action,"tools_configured":m.tools})
    }).collect::<Vec<_>>()).unwrap_or_default();
    let cfg = revision.map(ConfigRevision::config);
    json!({"journal":"verified","store_version":tenon_store::STORE_VERSION,"config_revision":revision.map(ConfigRevision::revision),
        "models":models,"limits":{"max_queued":cfg.and_then(|c|c.limits.max_queued).unwrap_or(128),"max_input_bytes":cfg.and_then(|c|c.limits.max_input_bytes).unwrap_or(1<<20)}})
}
pub async fn probe(model: &Model) -> Result<Value, (u8, String)> {
    let client = client(model).map_err(|why| (2, why.to_owned()))?;
    let token = credential(model);
    let result = tokio::time::timeout(Duration::from_secs(5), client.probe_model(token.as_deref()))
        .await
        .map_err(|_| (4, "model catalog deadline exceeded".to_owned()))?;
    let result = result.map_err(|e| {
        (
            match e.class {
                FailureClass::InvalidRequest => 2,
                FailureClass::Denied => 3,
                _ => 4,
            },
            e.reason.to_owned(),
        )
    })?;
    Ok(
        json!({"kind":model.kind,"catalog":"available","model":result.model,"tools_configured":model.tools,"tools_declared_by_provider":result.catalog_tools}),
    )
}
