//! Restricted native host for local Tenon components.
#![forbid(unsafe_code)]
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tenon_protocol::json;
use thiserror::Error;
use wasmtime::{
    Config, Engine, Store, StoreLimits, StoreLimitsBuilder, UpdateDeadline,
    component::{Component, HasSelf, Linker},
};

mod bindings {
    wasmtime::component::bindgen!({
        path: "../../specification/contracts/tenon-plugin.wit",
        world: "extension",
    });
}

use bindings::tenon::plugin::types::{Failure, FailureCode, Request, Response};

#[derive(Debug, Error)]
pub enum Error {
    #[error("invalid plugin manifest or operation schemas")]
    Manifest,
    #[error("component digest mismatch")]
    Digest,
    #[error("unsupported or invalid component")]
    Component,
    #[error("component resource limit exceeded")]
    Limit,
    #[error("plugin operation is disabled or unregistered")]
    Disabled,
    #[error("component trapped")]
    Trap,
    #[error("component exceeded its execution deadline")]
    Timeout,
    #[error("input or output violates the operation contract")]
    Payload,
    #[error("guest reported failure")]
    Guest,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[derive(Clone, Copy, Deserialize, serde::Serialize)]
pub struct Limits {
    pub fuel: u64,
    pub memory_bytes: usize,
    pub timeout_ms: u64,
    pub max_output_bytes: usize,
}
#[derive(Deserialize)]
struct Operation {
    id: String,
    kind: String,
    input_schema: Value,
    output_schema: Value,
}
#[derive(Deserialize)]
struct Manifest {
    id: String,
    version: String,
    sha256: String,
    capabilities: BTreeSet<String>,
    operations: Vec<Operation>,
    limits: Limits,
}

static MANIFEST: LazyLock<jsonschema::Validator> = LazyLock::new(|| {
    let schema = serde_json::from_str(include_str!(
        "../../../specification/schemas/plugin.schema.json"
    ))
    .expect("embedded manifest schema is JSON");
    jsonschema::validator_for(&schema).expect("embedded manifest schema compiles")
});

/// A mediated host service must finish within the provided deadline and recheck current
/// authority. The callback receives the guest's operation and tainted input only.
pub trait Gate: Send {
    fn invoke(&mut self, operation: &str, input: Value, deadline: Instant)
    -> Result<Value, Denied>;
}
#[derive(Debug)]
pub struct Denied;

struct HostState {
    limits: StoreLimits,
    deadline: Instant,
    revoked: Arc<AtomicBool>,
    capabilities: BTreeSet<String>,
    gate: Box<dyn Gate>,
    max_output: usize,
}
impl bindings::tenon::plugin::types::Host for HostState {}
impl bindings::tenon::plugin::host::Host for HostState {
    fn invoke(&mut self, request: Request) -> Result<Response, Failure> {
        let fail = |code| Failure {
            code,
            message: "host operation rejected".into(),
        };
        if self.revoked.load(Ordering::Acquire)
            || Instant::now() >= self.deadline
            || !self.capabilities.contains(&request.operation)
        {
            return Err(fail(FailureCode::Denied));
        }
        if request.input_json.len() > self.max_output {
            return Err(fail(FailureCode::Limit));
        }
        let input = json::parse_strict(request.input_json.as_bytes())
            .map_err(|_| fail(FailureCode::InvalidInput))?;
        let result = self
            .gate
            .invoke(&request.operation, input, self.deadline)
            .map_err(|_| fail(FailureCode::Denied))?;
        let output_json =
            serde_json::to_string(&result).map_err(|_| fail(FailureCode::Internal))?;
        if output_json.len() > self.max_output {
            return Err(fail(FailureCode::Limit));
        }
        Ok(Response { output_json })
    }
}

struct Validators {
    input: jsonschema::Validator,
    output: jsonschema::Validator,
    verifier: bool,
}

pub struct Plugin {
    id: String,
    version: String,
    digest: String,
    limits: Limits,
    engine: Engine,
    pre: bindings::ExtensionPre<HostState>,
    operations: BTreeMap<String, Validators>,
    capabilities: BTreeSet<String>,
    disabled: Arc<AtomicBool>,
}
// Wasmtime may elide unused imports during compilation. Check the declared
// outer ABI first, including type-only interfaces absent from the runtime linker.
fn check_host_imports(bytes: &[u8]) -> Result<(), Error> {
    use wasmparser::{Parser, Payload};
    let mut depth = 0;
    for payload in Parser::new(0).parse_all(bytes) {
        match payload.map_err(|_| Error::Component)? {
            Payload::Version { .. } => depth += 1,
            Payload::End(_) => depth -= 1,
            Payload::ComponentImportSection(imports) if depth == 1 => {
                for import in imports {
                    let name = import.map_err(|_| Error::Component)?.name;
                    if !matches!(
                        name.name,
                        "tenon:plugin/types@1.0.0" | "tenon:plugin/host@1.0.0"
                    ) || name.implements.is_some()
                        || name.external_id.is_some()
                        || name.version_suffix.is_some()
                    {
                        return Err(Error::Component);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

impl Plugin {
    /// Hashes, typechecks imports and validates exports before an operator may activate it.
    pub fn stage(manifest: &[u8], bytes: &[u8], ceiling: Limits) -> Result<Self, Error> {
        if manifest.len() > 1 << 20 || bytes.len() > 16 << 20 {
            return Err(Error::Limit);
        }
        let value = json::parse_strict(manifest).map_err(|_| Error::Manifest)?;
        if !MANIFEST.is_valid(&value) {
            return Err(Error::Manifest);
        }
        let manifest: Manifest = serde_json::from_value(value).map_err(|_| Error::Manifest)?;
        if format!("{:x}", Sha256::digest(bytes)) != manifest.sha256 {
            return Err(Error::Digest);
        }
        check_host_imports(bytes)?;
        let limits = manifest.limits;
        if limits.memory_bytes > ceiling.memory_bytes
            || limits.fuel > ceiling.fuel
            || limits.timeout_ms > ceiling.timeout_ms
            || limits.max_output_bytes > ceiling.max_output_bytes
            || manifest.operations.len() > 256
        {
            return Err(Error::Limit);
        }
        let mut operations = BTreeMap::new();
        for op in manifest.operations {
            let validators = Validators {
                input: jsonschema::validator_for(&op.input_schema).map_err(|_| Error::Manifest)?,
                output: jsonschema::validator_for(&op.output_schema)
                    .map_err(|_| Error::Manifest)?,
                verifier: op.kind == "verifier",
            };
            if operations.insert(op.id, validators).is_some() {
                return Err(Error::Manifest);
            }
        }
        let mut config = Config::new();
        config
            .consume_fuel(true)
            .epoch_interruption(true)
            .wasm_component_model(true);
        let engine = Engine::new(&config).map_err(|_| Error::Component)?;
        let component = Component::from_binary(&engine, bytes).map_err(|_| Error::Component)?;
        let mut linker = Linker::<HostState>::new(&engine);
        bindings::Extension::add_to_linker::<_, HasSelf<HostState>>(&mut linker, |state| state)
            .map_err(|_| Error::Component)?;
        let pre = bindings::ExtensionPre::new(
            linker
                .instantiate_pre(&component)
                .map_err(|_| Error::Component)?,
        )
        .map_err(|_| Error::Component)?;
        Ok(Self {
            id: manifest.id,
            version: manifest.version,
            digest: manifest.sha256,
            limits,
            engine,
            pre,
            operations,
            capabilities: manifest.capabilities,
            disabled: Arc::new(AtomicBool::new(true)),
        })
    }
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn version(&self) -> &str {
        &self.version
    }
    pub fn digest(&self) -> &str {
        &self.digest
    }
    /// Check the sealed local-only tool profile before committing a claim.
    pub fn check_local_tool(&self, operation: &str, input: &Value) -> Result<Limits, Error> {
        let validator = self.operations.get(operation).ok_or(Error::Disabled)?;
        if validator.verifier || !self.capabilities.is_empty() {
            return Err(Error::Disabled);
        }
        if !validator.input.is_valid(input) {
            return Err(Error::Payload);
        }
        if serde_json::to_vec(input).map_err(|_| Error::Payload)?.len() > 1 << 20 {
            return Err(Error::Limit);
        }
        Ok(self.limits)
    }
    pub fn activate(&mut self) {
        self.disabled = Arc::new(AtomicBool::new(false));
    }
    pub fn revocation(&self) -> Revocation {
        Revocation(self.disabled.clone())
    }

    /// Runs at most one guest instance per handle. The external supervisor supplies
    /// the intersection of current host, principal, workspace and run capabilities.
    pub fn invoke(
        &mut self,
        operation: &str,
        input: &Value,
        allowed: &BTreeSet<String>,
        gate: Box<dyn Gate>,
    ) -> Result<Value, Error> {
        let validator = self.operations.get(operation).ok_or(Error::Disabled)?;
        if self.disabled.load(Ordering::Acquire) {
            return Err(Error::Disabled);
        }
        if !validator.input.is_valid(input) {
            return Err(Error::Payload);
        }
        let input_json = serde_json::to_string(input).map_err(|_| Error::Payload)?;
        if input_json.len() > 1 << 20 {
            return Err(Error::Limit);
        }
        let timeout = Duration::from_millis(self.limits.timeout_ms);
        let deadline = Instant::now() + timeout;
        let capabilities = self
            .capabilities
            .intersection(allowed)
            .filter(|cap| !validator.verifier || cap.as_str() == "workspace_read")
            .cloned()
            .collect();
        let state = HostState {
            limits: StoreLimitsBuilder::new()
                .memory_size(self.limits.memory_bytes)
                .instances(16)
                .tables(8)
                .memories(1)
                .table_elements(4096)
                .build(),
            deadline,
            revoked: self.disabled.clone(),
            capabilities,
            gate,
            max_output: self.limits.max_output_bytes,
        };
        let mut store = Store::new(&self.engine, state);
        store.limiter(|state| &mut state.limits);
        store.set_fuel(self.limits.fuel).map_err(|_| Error::Limit)?;
        store.set_epoch_deadline(1);
        store.epoch_deadline_callback(|context| {
            if context.data().revoked.load(Ordering::Acquire)
                || Instant::now() >= context.data().deadline
            {
                return Err(wasmtime::Error::msg("component interrupted"));
            }
            Ok(UpdateDeadline::Continue(1))
        });
        let engine = self.engine.clone();
        let (stop, signal) = std::sync::mpsc::channel::<()>();
        let timer = std::thread::Builder::new()
            .name("tenon-plugin-deadline".into())
            .spawn(move || {
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                    signal.recv_timeout(Duration::from_millis(1))
                {
                    engine.increment_epoch();
                }
            })?;
        let trap = |_| {
            if Instant::now() >= deadline {
                Error::Timeout
            } else {
                Error::Trap
            }
        };
        let result = (|| {
            let instance = self.pre.instantiate(&mut store).map_err(trap)?;
            let response = instance
                .tenon_plugin_guest()
                .call_run(
                    &mut store,
                    &Request {
                        operation: operation.into(),
                        input_json,
                    },
                )
                .map_err(trap)?
                .map_err(|_| Error::Guest)?;
            if Instant::now() >= deadline {
                return Err(Error::Timeout);
            }
            if self.disabled.load(Ordering::Acquire) {
                return Err(Error::Trap);
            }
            if response.output_json.len() > self.limits.max_output_bytes {
                return Err(Error::Limit);
            }
            let output =
                json::parse_strict(response.output_json.as_bytes()).map_err(|_| Error::Payload)?;
            if !validator.output.is_valid(&output) {
                return Err(Error::Payload);
            }
            Ok(output)
        })();
        drop(stop);
        timer.join().map_err(|_| Error::Trap)?;
        result
    }
}
#[derive(Clone)]
pub struct Revocation(Arc<AtomicBool>);
impl Revocation {
    pub fn disable(&self) {
        self.0.store(true, Ordering::Release);
    }
}
