use crate::{Error, Limits, VERSION, wire};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    path::PathBuf,
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::BufReader,
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::oneshot,
};

/// Executable, environment, working directory and connection identity come from
/// trusted operator configuration. Only the supplied environment is inherited.
pub struct Connection {
    pub name: String,
    pub executable: PathBuf,
    pub cwd: PathBuf,
    pub args: Vec<OsString>,
    pub environment: BTreeMap<OsString, OsString>,
    pub limits: Limits,
}

#[derive(Debug, Clone)]
pub struct RemoteTool {
    pub qualified_name: String,
    pub name: String,
    pub revision: String,
    /// Untrusted provider metadata. Never use annotations as execution authority.
    pub descriptor: Value,
}

pub struct Peer {
    name: String,
    limits: Limits,
    child: Option<Child>,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    sequence: u64,
    in_flight: bool,
    epoch: u64,
    catalog: BTreeMap<String, RemoteTool>,
}

impl Peer {
    pub async fn connect(config: Connection) -> Result<Self, Error> {
        let limits = config.limits.validate()?;
        if !config.executable.is_absolute()
            || !config.cwd.is_absolute()
            || config.name.is_empty()
            || config.name.len() > 64
            || !config
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(Error::InvalidConfig);
        }
        let mut child = Command::new(config.executable)
            .args(config.args)
            .current_dir(config.cwd)
            .env_clear()
            .envs(config.environment)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let input = child.stdin.take().ok_or(Error::Closed)?;
        let output = BufReader::new(child.stdout.take().ok_or(Error::Closed)?);
        let mut peer = Self {
            name: config.name,
            limits,
            child: Some(child),
            input: Some(input),
            output,
            sequence: 0,
            in_flight: false,
            epoch: 0,
            catalog: BTreeMap::new(),
        };
        let info=peer.exchange("initialize",json!({"protocolVersion":VERSION,"clientInfo":{"name":"tenon","version":env!("CARGO_PKG_VERSION")},"capabilities":{}}),None).await?;
        if info["protocolVersion"] != VERSION
            || !info["serverInfo"]["name"].is_string()
            || !info["serverInfo"]["version"].is_string()
            || !info["capabilities"]["tools"].is_object()
        {
            return Err(Error::Protocol);
        }
        tokio::time::timeout(
            limits.timeout,
            peer.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"})),
        )
        .await
        .map_err(|_| Error::Timeout)??;
        Ok(peer)
    }

    pub async fn shutdown(&mut self) -> Result<(), Error> {
        // Closing stdin lets a conformant peer finish; retain the child until reaped.
        drop(self.input.take());
        if let Some(child) = self.child.as_mut() {
            match tokio::time::timeout(
                self.limits.timeout.min(Duration::from_secs(2)),
                child.wait(),
            )
            .await
            {
                Ok(status) => {
                    status?;
                }
                Err(_) => child.kill().await?,
            }
        }
        self.child.take();
        Ok(())
    }

    async fn send(&mut self, value: &Value) -> Result<(), Error> {
        wire::write(
            self.input.as_mut().ok_or(Error::Closed)?,
            value,
            self.limits.frame_bytes,
        )
        .await
    }

    async fn exchange(
        &mut self,
        method: &str,
        params: Value,
        cancel: Option<oneshot::Receiver<()>>,
    ) -> Result<Value, Error> {
        if self.in_flight || self.input.is_none() {
            return Err(Error::Closed);
        }
        let next = self.sequence.checked_add(1).ok_or(Error::Limit)?;
        if next > self.limits.max_requests as u64 {
            return Err(Error::Limit);
        }
        self.sequence = next;
        let id = next.to_string();
        let msg = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        let encoded = wire::encode(&msg, self.limits.frame_bytes)?;
        let input = self.input.as_mut().ok_or(Error::Closed)?;
        self.in_flight = true;
        let deadline = tokio::time::Instant::now() + self.limits.timeout;
        let mut sent = false;
        let result = match tokio::time::timeout_at(deadline, wire::send_bytes(input, encoded)).await
        {
            Ok(Ok(())) => {
                sent = true;
                let wait = self.response(&id);
                tokio::pin!(wait);
                tokio::select! {
                    reply=&mut wait=>reply,
                    _=tokio::time::sleep_until(deadline)=>Err(Error::Timeout),
                    _=async {match cancel {Some(rx)=>{ if rx.await.is_err(){std::future::pending::<()>().await;} },None=>std::future::pending::<()>().await}}, if method=="tools/call"=>Err(Error::OutcomeUnknown),
                }
            }
            Ok(Err(e)) => Err(e),
            Err(_) => Err(Error::Timeout),
        };
        // Cancellation of the Rust future itself leaves in_flight latched. A later
        // invocation cannot consume its reply or reuse its ID.
        if result.is_ok() || matches!(result, Err(Error::Peer(_))) {
            self.in_flight = false;
            return result;
        }
        if sent
            && method == "tools/call"
            && matches!(result, Err(Error::Timeout | Error::OutcomeUnknown))
        {
            let notification = json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":id}});
            let _ =
                tokio::time::timeout(Duration::from_millis(100), self.send(&notification)).await;
        }
        let _ = self.shutdown().await;
        if method == "tools/call" {
            Err(Error::OutcomeUnknown)
        } else {
            result
        }
    }

    async fn response(&mut self, id: &str) -> Result<Value, Error> {
        loop {
            let message = wire::read(&mut self.output, self.limits.frame_bytes)
                .await?
                .ok_or(Error::Closed)?;
            if message["jsonrpc"] != "2.0" {
                return Err(Error::Protocol);
            }
            if let Some(method) = message.get("method").and_then(Value::as_str) {
                if let Some(peer_id) = message.get("id") {
                    if !peer_id.is_string() && !peer_id.is_i64() {
                        return Err(Error::Protocol);
                    }
                    let reply = if method == "ping" {
                        json!({"jsonrpc":"2.0","id":peer_id,"result":{}})
                    } else {
                        wire::fault(peer_id.clone(), -32601, "Method not found")
                    };
                    self.send(&reply).await?;
                } else if method == "notifications/tools/list_changed" {
                    self.epoch = self.epoch.checked_add(1).ok_or(Error::Limit)?;
                    self.catalog.clear();
                }
                continue;
            }
            if message["id"].as_str() != Some(id)
                || message.get("error").is_some() == message.get("result").is_some()
            {
                return Err(Error::Protocol);
            }
            if let Some(error) = message.get("error") {
                return Err(Error::Peer(
                    error
                        .get("code")
                        .and_then(Value::as_i64)
                        .ok_or(Error::Protocol)?,
                ));
            }
            let result = message
                .get("result")
                .filter(|v| v.is_object())
                .ok_or(Error::Protocol)?;
            return Ok(result.clone());
        }
    }

    /// Collects all pages before replacing the previous descriptor set. An invalidation
    /// during discovery discards the partial snapshot and requires a fresh discovery.
    pub async fn discover(&mut self) -> Result<&BTreeMap<String, RemoteTool>, Error> {
        self.catalog = collect_tools(self, self.name.clone(), self.limits).await?;
        Ok(&self.catalog)
    }

    /// The caller must already hold a current Gate decision for this connection,
    /// descriptor revision and argument set. No automatic tool-call retry occurs.
    pub async fn call(
        &mut self,
        qualified: &str,
        revision: &str,
        arguments: Map<String, Value>,
        cancel: Option<oneshot::Receiver<()>>,
    ) -> Result<Value, Error> {
        self.call_with_claim(
            qualified,
            revision,
            arguments,
            cancel,
            |_| Ok(()),
            || Ok(()),
        )
        .await
    }

    /// Recheck the descriptor and arguments before consuming the host's single-use claim.
    pub async fn call_with_claim(
        &mut self,
        qualified: &str,
        revision: &str,
        arguments: Map<String, Value>,
        mut cancel: Option<oneshot::Receiver<()>>,
        observe: impl FnOnce(&BTreeMap<String, RemoteTool>) -> Result<(), Error>,
        claim: impl FnOnce() -> Result<(), Error>,
    ) -> Result<Value, Error> {
        if cancel.as_mut().is_some_and(|rx| rx.try_recv().is_ok()) {
            return Err(Error::Cancelled);
        }
        let current = self.discover().await?;
        observe(current)?;
        let tool = current
            .get(qualified)
            .filter(|t| t.revision == revision)
            .ok_or(Error::StaleDescriptor)?;
        let schema = jsonschema::validator_for(&tool.descriptor["inputSchema"])
            .map_err(|_| Error::Protocol)?;
        let arguments = Value::Object(arguments);
        if !schema.is_valid(&arguments) {
            return Err(Error::Arguments);
        }
        let params = json!({"name":tool.name,"arguments":arguments});
        if cancel.as_mut().is_some_and(|rx| rx.try_recv().is_ok()) {
            return Err(Error::Cancelled);
        }
        let epoch = self.epoch;
        claim()?;
        let value = self.exchange("tools/call", params, cancel).await?;
        if self.epoch != epoch {
            return Err(Error::OutcomeUnknown);
        }
        if !value["content"].is_array() || value.get("isError").is_some_and(|v| !v.is_boolean()) {
            return Err(Error::OutcomeUnknown);
        }
        Ok(value)
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        drop(self.input.take());
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let _ = child.wait().await;
                });
            }
        }
    }
}
pub(crate) trait Discovery {
    fn page(
        &mut self,
        args: Value,
    ) -> impl std::future::Future<Output = Result<Value, Error>> + Send;
    fn epoch(&self) -> u64;
}
impl Discovery for Peer {
    async fn page(&mut self, args: Value) -> Result<Value, Error> {
        self.exchange("tools/list", args, None).await
    }
    fn epoch(&self) -> u64 {
        self.epoch
    }
}

pub(crate) async fn collect_tools(
    client: &mut impl Discovery,
    connection: String,
    limits: Limits,
) -> Result<BTreeMap<String, RemoteTool>, Error> {
    let initial = client.epoch();
    let mut next = Value::Null;
    let mut cursors = BTreeSet::new();
    let mut staged = BTreeMap::new();
    let mut bytes = 0usize;
    for _ in 0..limits.max_pages {
        let args = if next.is_null() {
            json!({})
        } else {
            json!({"cursor":next})
        };
        let page = client.page(args).await?;
        if client.epoch() != initial {
            return Err(Error::StaleDescriptor);
        }
        for descriptor in page["tools"].as_array().ok_or(Error::Protocol)? {
            let name = descriptor["name"]
                .as_str()
                .filter(|n| !n.is_empty() && n.len() <= 128)
                .ok_or(Error::Protocol)?;
            if descriptor["inputSchema"]["type"] != "object" {
                return Err(Error::Protocol);
            }
            let canonical =
                tenon_protocol::json::canonical(descriptor).map_err(|_| Error::Protocol)?;
            bytes = bytes.checked_add(canonical.len()).ok_or(Error::Limit)?;
            if bytes > limits.catalog_bytes || staged.len() >= limits.max_tools {
                return Err(Error::Limit);
            }
            let qualified_name = format!("{connection}:{name}");
            let remote = RemoteTool {
                qualified_name: qualified_name.clone(),
                name: name.into(),
                revision: format!("{:x}", Sha256::digest(&canonical)),
                descriptor: descriptor.clone(),
            };
            if staged.insert(qualified_name, remote).is_some() {
                return Err(Error::Protocol);
            }
        }
        match page.get("nextCursor") {
            None => {
                return Ok(staged);
            }
            Some(cursor) => {
                let cursor = cursor
                    .as_str()
                    .filter(|c| !c.is_empty())
                    .ok_or(Error::Protocol)?;
                if !cursors.insert(cursor.to_owned()) {
                    return Err(Error::Protocol);
                }
                next = json!(cursor);
            }
        }
    }
    Err(Error::Limit)
}
