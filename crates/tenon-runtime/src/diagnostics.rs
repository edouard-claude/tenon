use crate::config::{ConfigRevision, Model, Provider};
use serde_json::{Value, json};
use std::time::Duration;
use tenon_inference::{Endpoint, FailureClass, InferenceClient, Limits};

fn client(model: &Model) -> Result<InferenceClient, &'static str> {
    let kind = match model.kind {
        Provider::Mlx => Endpoint::Mlx,
        Provider::Openrouter => Endpoint::OpenRouter,
        Provider::Codex => return Err("use the isolated Codex delegation profile"),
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
fn codex_status(model: &Model) -> (&'static str, &'static str) {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return (
            "unavailable",
            "use the verified Linux x86_64 Docker delegation profile",
        );
    }
    if model.sandbox_profile.as_deref() != Some("review_isolation") {
        return (
            "unavailable",
            "configure the review_isolation sandbox profile",
        );
    }
    if !model
        .codex_executable
        .as_ref()
        .is_some_and(|p| p.is_absolute() && p.symlink_metadata().is_ok_and(|m| m.is_file()))
    {
        return (
            "unavailable",
            "install the pinned Linux Codex executable at the configured absolute path",
        );
    }
    if !std::path::Path::new("/usr/bin/docker").is_file()
        || !std::path::Path::new("/var/run/docker.sock").exists()
    {
        return (
            "unavailable",
            "install Docker and start the local engine for the isolated companion",
        );
    }
    (
        "configured",
        "run models probe to verify the binary, then select an isolated companion with delegate prepare",
    )
}

pub fn model_status(m: &Model) -> (&'static str, &'static str) {
    if matches!(m.kind, Provider::Codex) {
        return codex_status(m);
    }
    match client(m) {
        Err(reason) => ("unavailable", reason),
        Ok(_) if matches!(m.kind, Provider::Openrouter) && m.inference_credential().is_none() => {
            ("unavailable", "set the configured process secret")
        }
        Ok(_) if matches!(m.kind, Provider::Mlx) && m.secret_ref.is_some() => {
            ("unavailable", "use a credential-free loopback MLX profile")
        }
        Ok(_) if matches!(m.kind, Provider::Mlx) => (
            "configured",
            "start the local MLX service with this model, then run models probe",
        ),
        Ok(_) => ("configured", "run models probe for catalog availability"),
    }
}
pub fn report(revision: Option<&ConfigRevision>) -> Value {
    let models=revision.map(|r|r.config().models.iter().map(|(id,m)|{
        let (status,action)=model_status(m);
        json!({"id":id,"kind":m.kind,"model":m.model,"status":status,"action":action,"tools_configured":m.tools})
    }).collect::<Vec<_>>()).unwrap_or_default();
    let cfg = revision.map(ConfigRevision::config);
    json!({"journal":"verified","store_version":tenon_store::STORE_VERSION,"config_revision":revision.map(ConfigRevision::revision),
        "models":models,"limits":{"max_queued":cfg.and_then(|c|c.limits.max_queued).unwrap_or(128),"max_input_bytes":cfg.and_then(|c|c.limits.max_input_bytes).unwrap_or(1<<20)}})
}
pub async fn probe(model: &Model) -> Result<Value, (u8, String)> {
    if matches!(model.kind, Provider::Codex) {
        let (status, action) = codex_status(model);
        if status != "configured" {
            return Err((4, action.to_owned()));
        }
        let path = model
            .codex_executable
            .clone()
            .ok_or_else(|| (2, "configure codex_executable".to_owned()))?;
        tokio::task::spawn_blocking(move || tenon_codex::container::verify_linux_binary(&path))
            .await
            .map_err(|_| (4, "Codex executable check failed".to_owned()))?
            .map_err(|_| {
                (
                    3,
                    "install the executable matching the pinned Linux SHA-256".to_owned(),
                )
            })?;
        return Ok(
            json!({"kind":"codex","version":tenon_codex::VERSION,"executable_sha256":tenon_codex::container::LINUX_BINARY,
            "profile":"review_isolation","executable":"verified","companion":"checked_at_dispatch"}),
        );
    }
    let client = client(model).map_err(|why| (2, why.to_owned()))?;
    let token = model.inference_credential();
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
