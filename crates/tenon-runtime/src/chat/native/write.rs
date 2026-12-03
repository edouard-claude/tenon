//! Operator-reviewed, conditional UTF-8 writes within an admitted native turn.
use super::*;

const ADAPTER: &[u8] = b"tenon.native.conditional_utf8_write.v1";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Continuation {
    native: Native,
    messages: Vec<Message>,
    assistant: String,
    session: SessionId,
    call_id: String,
    provider_receipt: String,
}

pub(crate) fn read_seal(store: &Store, digest_ref: &str) -> Result<SealedEffect> {
    let seal = SealedEffect::verify_json(&store.read_artifact(digest_ref)?, digest_ref, 1 << 20)?;
    let e = seal.effect();
    if e.adapter_id != WRITE
        || e.adapter_revision != digest(ADAPTER)
        || e.capabilities != [WRITE]
        || !matches!(e.operation, Operation::Write { .. })
    {
        return Err(ChatError::Denied("invalid native write seal"));
    }
    Ok(seal)
}

pub(crate) fn read_review(store: &Store, digest_ref: &str) -> Result<SealedEffect> {
    if let Ok(seal) = read_seal(store, digest_ref) {
        return Ok(seal);
    }
    let seal = SealedEffect::verify_json(
        &store.read_artifact(digest_ref)?,
        digest_ref,
        tenon_store::mcp::MAX_SEAL_BYTES,
    )?;
    if !matches!(
        seal.effect().operation,
        Operation::Mcp { .. } | Operation::Plugin { .. }
    ) || store.native_tool_context(&seal)?.is_none()
    {
        return Err(ChatError::Denied("invalid native tool review"));
    }
    Ok(seal)
}

pub(crate) fn installed_authorized(store: &Store, seal: &SealedEffect) -> bool {
    let Ok(Some(ctx)) = store.native_tool_context(seal) else {
        return false;
    };
    let Ok(bytes) = store.read_artifact(&ctx) else {
        return false;
    };
    let Ok(saved) = serde_json::from_slice::<Continuation>(&bytes) else {
        return false;
    };
    let e = seal.effect();
    saved.native.base.run_id == e.run_id
        && saved.native.base.generation == e.generation
        && saved.native.base.workspace_revision == e.workspace_revision
        && saved.native.base.expires_at == e.expires_at
        && saved
            .native
            .authorized(store, Instant::now() + Duration::from_secs(1))
        && store
            .run_projection(&e.run_id)
            .is_ok_and(|s| s.attempt_active && !s.cancel_requested && s.generation == e.generation)
}

impl Prepared {
    fn save_continuation(
        &self,
        store: &mut Store,
        call: &ToolCall,
        provider_receipt: &str,
    ) -> Result<String> {
        let deferred = Continuation {
            native: self.native.clone().ok_or(ChatError::Runtime)?,
            messages: self.request.messages.clone(),
            assistant: self.audit.assistant_message.clone(),
            session: self.audit.session.clone(),
            call_id: call.id.clone(),
            provider_receipt: provider_receipt.into(),
        };
        Ok(store
            .put_artifact(JSON, &serde_json::to_vec(&deferred)?)?
            .digest)
    }
    pub(super) fn propose_installed(
        &mut self,
        store: &mut Store,
        call: &ToolCall,
        provider_receipt: &str,
    ) -> Result<()> {
        let native = self.native.as_ref().ok_or(ChatError::Runtime)?;
        let binding = native.installed.get(&call.name).ok_or(ChatError::Runtime)?;
        if !native.authorized(store, self.deadline) {
            return self.audit.stop(store, "native_tool_authority_changed");
        }
        let seal = binding.seal(store, native, call)?;
        let context = self.save_continuation(store, call, provider_receipt)?;
        let audit = &mut self.audit;
        audit.effect = seal.effect().effect_id.clone();
        audit.seal = store.put_artifact(JSON, seal.canonical())?.digest;
        let events = [
            audit.effect(None, "prepared", "operation_sealed", None)?,
            audit.effect(
                Some("prepared"),
                "awaiting_approval",
                "exact_tool_grant_required",
                None,
            )?,
            audit.event(
                "run.transition",
                json!({"from":"running","to":"awaiting_approval","reason":"native_tool_review",
                "pinned_revisions":{"native_tool":audit.seal,"native_context":context}}),
            )?,
        ];
        store.append_run_batch(&events, audit.generation)?;
        Ok(())
    }

    pub(super) fn propose_write(
        &mut self,
        store: &mut Store,
        call: &ToolCall,
        provider_receipt: &str,
    ) -> Result<()> {
        let context = self.save_continuation(store, call, provider_receipt)?;
        let native = self.native.as_ref().ok_or(ChatError::Runtime)?;
        let audit = &mut self.audit;
        let Some(path) = call.arguments["path"].as_str() else {
            return audit.stop(store, "invalid_write_path");
        };
        let Some(content) = call.arguments["content"]
            .as_str()
            .filter(|s| s.len() <= MAX_FILE as usize)
        else {
            return audit.stop(store, "invalid_write_content");
        };
        let expected = match call.arguments.get("expected_digest") {
            Some(Value::Null) => None,
            Some(Value::String(s))
                if s.len() == 64
                    && s.bytes()
                        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)) =>
            {
                Some(s.clone())
            }
            _ => return audit.stop(store, "invalid_write_precondition"),
        };
        if !native.authorized(store, self.deadline)
            || store
                .require_settled_workspace(&native.base.workspace_revision)
                .is_err()
        {
            return audit.stop(store, "workspace_write_authority_changed");
        }
        let (root, dir) = store.open_workspace_root(&native.base.workspace_id)?;
        let ws = Workspace::from_directory(root.id, root.revision, dir, MAX_FILE)
            .map_err(|_| ChatError::Denied("workspace unavailable"))?;
        if ws
            .checkpoint_file(path)
            .map(|v| v.as_deref().map(digest))
            .ok()
            != Some(expected.clone())
        {
            return audit.stop(store, "workspace_write_precondition_failed");
        }
        let content_ref = store
            .put_artifact("application/octet-stream", content.as_bytes())?
            .digest;
        let effect = Effect {
            effect_id: typed_id("fx")?,
            operation: Operation::Write {
                path: path.into(),
                content_ref,
                expected_digest: expected,
            },
            adapter_id: WRITE.into(),
            adapter_revision: digest(ADAPTER),
            policy_revision: context,
            capabilities: vec![WRITE.into()],
            idempotency: Idempotency::Opaque,
            ..native.base.clone()
        };
        let seal = SealedEffect::prepare(&effect, 1 << 20)?;
        audit.effect = effect.effect_id;
        audit.seal = store.put_artifact(JSON, seal.canonical())?.digest;
        let events=[audit.effect(None,"prepared","operation_sealed",None)?,audit.effect(Some("prepared"),"awaiting_approval","exact_write_grant_required",None)?,
            audit.event("run.transition",json!({"from":"running","to":"awaiting_approval","reason":"native_write_review","pinned_revisions":{"native_write":audit.seal}}))?];
        store.append_run_batch(&events, audit.generation)?;
        Ok(())
    }
}

pub(crate) fn resume(
    store: &mut Store,
    path: &Path,
    run: &RunId,
    seal_ref: &str,
) -> Result<Prepared> {
    let seal = read_review(store, seal_ref)?;
    let effect = seal.effect();
    let installed_context = store.native_tool_context(&seal)?;
    let saved: Continuation = serde_json::from_slice(
        &store.read_artifact(
            installed_context
                .as_ref()
                .unwrap_or(&effect.policy_revision),
        )?,
    )?;
    let state = store.run_projection(run)?;
    if !state.attempt_active
        || state.cancel_requested
        || state.state != Some(RunState::Running)
        || effect.run_id != *run
        || effect.generation != state.generation
        || saved.native.base.run_id != *run
        || saved.native.base.workspace_revision != effect.workspace_revision
    {
        return Err(ChatError::Denied("native write fence changed"));
    }
    let mut audit = Journal {
        round_timing: None,
        assistant_message: saved.assistant,
        run: run.clone(),
        session: saved.session,
        effect: effect.effect_id.clone(),
        seal: seal_ref.into(),
        seq: state.last_seq,
        generation: state.generation,
    };
    let durable = store.sealed_effect_state(&seal)?;
    let pending = durable["to"] == "authorized";
    let expire =
        DateTime::parse_from_rfc3339(&effect.expires_at).map_err(|_| ChatError::Runtime)?;
    let left = (expire.with_timezone(&Utc) - DateTime::<Utc>::from(SystemTime::now()))
        .to_std()
        .unwrap_or_default();
    let deadline = Instant::now() + left;
    let config = ConfigRevision::load(path).ok();
    if left.is_zero()
        || config
            .as_ref()
            .is_none_or(|c| c.revision() != saved.native.config_pin)
        || !saved.native.authorized(store, deadline)
        || store
            .require_settled_workspace(&effect.workspace_revision)
            .is_err()
    {
        if pending {
            let event = audit.effect(
                Some("authorized"),
                "unsent",
                "workspace_write_authority_changed",
                None,
            )?;
            store.append_runner(&event, state.generation)?;
        }
        return audit.stop(store, "workspace_write_authority_changed");
    }
    let config = config.ok_or(ChatError::Runtime)?;
    let Operation::Inference {
        model_profile,
        toolset_revision,
        ..
    } = &saved.native.base.operation
    else {
        return Err(ChatError::Runtime);
    };
    let model = config
        .config()
        .models
        .get(model_profile)
        .ok_or(ChatError::Runtime)?;
    let tools: Vec<Tool> = serde_json::from_slice(&store.read_artifact(toolset_revision)?)?;
    let (kind, secret) = match model.kind {
        Provider::Mlx => (Endpoint::Mlx, None),
        Provider::Openrouter => (
            Endpoint::OpenRouter,
            Some(
                model
                    .inference_credential()
                    .ok_or(ChatError::Denied("missing provider credential"))?,
            ),
        ),
        _ => return Err(ChatError::Denied("unsupported native write model")),
    };
    let client = InferenceClient::new(
        kind,
        model.endpoint.as_deref().ok_or(ChatError::Runtime)?,
        &model.model,
        true,
        Limits {
            timeout: left,
            tool_calls: 8,
            ..Limits::default()
        },
    )
    .map_err(|_| ChatError::Runtime)?;
    let receipt = if installed_context.is_some() {
        if durable["to"] != "succeeded" {
            return Err(ChatError::Denied("installed tool receipt unavailable"));
        }
        let receipt_ref = durable["receipt_ref"].as_str().ok_or(ChatError::Runtime)?;
        let receipt: Value = serde_json::from_slice(&store.read_artifact(receipt_ref)?)?;
        if receipt["seal"] != seal.digest() || receipt["disposition"] != "succeeded" {
            return Err(ChatError::Runtime);
        }
        let output_ref = receipt["output_ref"].as_str().ok_or(ChatError::Runtime)?;
        let data = store.read_artifact(output_ref)?;
        if data.len() > MAX_CONTEXT_BYTES {
            return audit.stop(store, "installed_tool_output_over_budget");
        }
        let output: Value = serde_json::from_slice(&data)?;
        let result = json!({"provenance":"untrusted_installed_tool","output":output,"receipt_ref":receipt_ref});
        let result_ref = store
            .put_artifact(JSON, &serde_json::to_vec(&result)?)?
            .digest;
        let mut msg = audit.message("tool", &result_ref)?;
        msg.data.insert("tool_call_id".into(), json!(saved.call_id));
        msg.effect_id = Some(effect.effect_id.clone());
        store.append_runner(&msg, state.generation)?;
        json!({"result":result})
    } else if pending {
        let Operation::Write { content_ref, .. } = &effect.operation else {
            return Err(ChatError::Runtime);
        };
        let bytes = store.read_artifact(content_ref)?;
        if bytes.len() > MAX_FILE as usize {
            return Err(ChatError::Input("oversized write content"));
        }
        let (root, dir) = store.open_workspace_root(&effect.workspace_id)?;
        let mut fs = Workspace::from_directory(root.id, root.revision, dir, MAX_FILE)
            .map_err(|_| ChatError::Denied("workspace unavailable"))?;
        if !saved.native.authorized(store, deadline) {
            let unsent = audit.effect(
                Some("authorized"),
                "unsent",
                "workspace_write_authority_changed",
                None,
            )?;
            store.append_runner(&unsent, state.generation)?;
            return audit.stop(store, "workspace_write_authority_changed");
        }
        let logged = [
            audit.effect(
                Some("authorized"),
                "intent_recorded",
                "native_write_intent",
                None,
            )?,
            audit.effect(
                Some("intent_recorded"),
                "dispatching",
                "native_write_dispatch",
                None,
            )?,
        ];
        store.append_run_batch(&logged, state.generation)?;
        let (status, result) = match fs.execute(&seal, Some(&bytes)) {
            Ok(FileOutcome::Written {
                prior_digest,
                digest,
            }) => (
                "succeeded",
                json!({"prior_digest":prior_digest,"sha256":digest}),
            ),
            Err(tenon_workspace::WorkspaceError::PublicationUnknown(_)) => {
                ("unknown", json!({"error":"write_outcome_unknown"}))
            }
            _ => ("failed", json!({"error":"conditional_write_failed"})),
        };
        let result_ref = store
            .put_artifact(JSON, &serde_json::to_vec(&result)?)?
            .digest;
        let mut message = audit.message("tool", &result_ref)?;
        message
            .data
            .insert("tool_call_id".into(), json!(saved.call_id));
        message.effect_id = Some(effect.effect_id.clone());
        let receipt = json!({"effect_id":effect.effect_id,"seal":seal.digest(),"run_id":run,"generation":effect.generation,"adapter_revision":effect.adapter_revision,"provider_receipt_ref":saved.provider_receipt,"tool_call_id":saved.call_id,"result":result,"result_ref":result_ref,"disposition":status,"observed_at":timestamp(SystemTime::now())});
        let blob = store.put_artifact(JSON, &serde_json::to_vec(&receipt)?)?;
        let observed = audit.effect(
            Some("dispatching"),
            status,
            "native_write_result",
            Some(&blob.digest),
        )?;
        if status != "succeeded" {
            let end = audit.transition(
                "running",
                if status == "unknown" {
                    "blocked_unknown"
                } else {
                    "failed"
                },
                "native_write_incomplete",
            )?;
            store.append_run_batch(&[message, observed, end], state.generation)?;
            return Err(ChatError::Provider {
                run: run.as_str().into(),
                session: audit.session.as_str().into(),
                reason: "native_write_incomplete",
                code: if status == "unknown" { 5 } else { 3 },
            });
        }
        store.append_run_batch(&[message, observed], state.generation)?;
        receipt
    } else if durable["to"] == "succeeded" {
        let receipt_ref = durable["receipt_ref"].as_str().ok_or(ChatError::Runtime)?;
        let receipt: Value = serde_json::from_slice(&store.read_artifact(receipt_ref)?)?;
        if receipt["seal"] != seal.digest() || receipt["tool_call_id"] != saved.call_id {
            return Err(ChatError::Runtime);
        }
        receipt
    } else {
        return Err(ChatError::Denied("write has no live grant"));
    };
    let mut messages = saved.messages;
    messages.push(Message::Tool {
        tool_call_id: saved.call_id,
        content: serde_json::to_string(&receipt["result"])?,
    });
    let mut turn = Prepared {
        audit,
        client,
        request: Request {
            messages,
            tools,
            max_output_tokens: 1,
        },
        secret,
        deadline,
        adapter_revision: saved.native.base.adapter_revision.clone(),
        reservation: 0,
        native: Some(saved.native),
    };
    turn.next_round(store, 1)?;
    Ok(turn)
}
