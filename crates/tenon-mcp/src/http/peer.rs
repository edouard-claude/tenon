use super::{ACCEPT, PROTOCOL, SESSION};
use crate::{
    Error, Limits, RemoteTool, VERSION,
    client::{Discovery, collect_tools},
    wire,
};
use reqwest::{
    Client, Method, Response, StatusCode, Url,
    header::{self, HeaderValue},
};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use tenon_network::{Network, loopback_host, pinned_client};
use tokio::sync::oneshot;

pub struct HttpConnection {
    pub name: String,
    pub endpoint: Url,
    pub bearer: String,
    pub limits: Limits,
}

pub struct HttpPeer {
    name: String,
    endpoint: Url,
    bearer: Option<HeaderValue>,
    client: Client,
    session: Option<HeaderValue>,
    initialized: bool,
    closed: bool,
    sequence: u64,
    epoch: u64,
    limits: Limits,
    catalog: BTreeMap<String, RemoteTool>,
}

impl HttpPeer {
    pub async fn connect(config: HttpConnection) -> Result<Self, Error> {
        let limits = config.limits.validate()?;
        if config.name.is_empty()
            || config.name.len() > 64
            || !config
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            || config.endpoint.query().is_some()
            || config.endpoint.fragment().is_some()
            || config.bearer.len() > 512
            || !config.bearer.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(Error::InvalidConfig);
        }
        let network = if config.endpoint.host_str().is_some_and(loopback_host) {
            Network::Loopback
        } else {
            Network::PublicHttps
        };
        let client = pinned_client(&config.endpoint, network, limits.timeout)
            .await
            .map_err(|err| match err {
                tenon_network::ConnectError::Timeout => Error::Timeout,
                tenon_network::ConnectError::Denied => Error::InvalidConfig,
                tenon_network::ConnectError::Unavailable => Error::Closed,
            })?;
        let bearer = if config.bearer.is_empty() {
            None
        } else {
            let mut value = HeaderValue::from_str(&format!("Bearer {}", config.bearer))
                .map_err(|_| Error::InvalidConfig)?;
            value.set_sensitive(true);
            Some(value)
        };
        let mut peer = Self {
            name: config.name,
            endpoint: config.endpoint,
            client,
            bearer,
            session: None,
            initialized: false,
            closed: false,
            sequence: 0,
            epoch: 0,
            limits,
            catalog: BTreeMap::new(),
        };
        peer.initialize().await?;
        Ok(peer)
    }

    fn request(&self, method: Method) -> reqwest::RequestBuilder {
        let mut req = self
            .client
            .request(method, self.endpoint.clone())
            .header(header::ACCEPT, ACCEPT);
        if let Some(bearer) = &self.bearer {
            req = req.header(header::AUTHORIZATION, bearer.clone());
        }
        if self.initialized {
            req = req.header(PROTOCOL, VERSION);
        }
        if let Some(session) = &self.session {
            req = req.header(SESSION, session.clone());
        }
        req
    }

    fn next_id(&mut self) -> Result<String, Error> {
        self.sequence = self.sequence.checked_add(1).ok_or(Error::Limit)?;
        if self.sequence > self.limits.max_requests as u64 {
            return Err(Error::Limit);
        }
        Ok(self.sequence.to_string())
    }

    async fn post(&self, msg: &Value) -> Result<Response, Error> {
        self.post_bytes(wire::encode(msg, self.limits.frame_bytes)?)
            .await
    }

    async fn post_bytes(&self, bytes: Vec<u8>) -> Result<Response, Error> {
        self.request(Method::POST)
            .header(header::CONTENT_TYPE, "application/json")
            .body(bytes)
            .send()
            .await
            .map_err(transport_error)
    }

    async fn initialize(&mut self) -> Result<(), Error> {
        self.initialized = false;
        self.session = None;
        self.sequence = 0;
        self.catalog.clear();
        let id = self.next_id()?;
        let init = json!({"jsonrpc":"2.0","id":id,"method":"initialize","params":{"protocolVersion":VERSION,"clientInfo":{"name":"tenon","version":env!("CARGO_PKG_VERSION")},"capabilities":{}}});
        let response = self.post(&init).await?;
        let session = response.headers().get(SESSION).cloned();
        if session.as_ref().is_some_and(|v| {
            v.as_bytes().is_empty()
                || v.as_bytes().len() > 512
                || !v.as_bytes().iter().all(u8::is_ascii_graphic)
        }) {
            return Err(Error::Protocol);
        }
        let result = self.result(response, &id).await?;
        if result["protocolVersion"] != VERSION
            || !result["capabilities"]["tools"].is_object()
            || !result["serverInfo"]["name"].is_string()
            || !result["serverInfo"]["version"].is_string()
        {
            return Err(Error::Protocol);
        }
        self.session = session.map(|mut value| {
            value.set_sensitive(true);
            value
        });
        self.initialized = true;
        let ready = self
            .post(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await?;
        if ready.status() != StatusCode::ACCEPTED {
            self.initialized = false;
            return Err(Error::Http(ready.status().as_u16()));
        }
        Ok(())
    }

    pub async fn discover(&mut self) -> Result<&BTreeMap<String, RemoteTool>, Error> {
        if self.closed {
            return Err(Error::Closed);
        }
        if !self.initialized {
            self.initialize().await?;
        }
        let name = self.name.clone();
        let limits = self.limits;
        self.catalog = match collect_tools(self, name.clone(), limits).await {
            Err(Error::Http(404)) if !self.initialized => {
                self.initialize().await?;
                collect_tools(self, name, limits).await?
            }
            other => other?,
        };
        Ok(&self.catalog)
    }

    /// The host has already authorized the pinned connection and input. An ambiguous
    /// call is never resubmitted, including after a lost session or SSE stream.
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
        let arguments = Value::Object(arguments);
        if !jsonschema::validator_for(&tool.descriptor["inputSchema"])
            .map_err(|_| Error::Protocol)?
            .is_valid(&arguments)
        {
            return Err(Error::Arguments);
        }
        let params = json!({"name":tool.name,"arguments":arguments});
        let id = self.next_id()?;
        let message = json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":params});
        if cancel.as_mut().is_some_and(|rx| rx.try_recv().is_ok()) {
            return Err(Error::Cancelled);
        }
        let epoch = self.epoch;
        let bytes = wire::encode(&message, self.limits.frame_bytes)?;
        claim()?;
        let wait = async {
            let response = self.post_bytes(bytes).await?;
            self.result(response, &id).await
        };
        let result = tokio::select! {
            result=wait=>result,
            _=async { if let Some(rx)=cancel && rx.await.is_ok(){return;} std::future::pending::<()>().await }=>Err(Error::Cancelled),
        };
        match result {
            Ok(v)
                if self.epoch == epoch
                    && v["content"].is_array()
                    && v.get("isError").is_none_or(Value::is_boolean) =>
            {
                Ok(v)
            }
            Err(e @ Error::Peer(_)) => Err(e),
            Err(Error::Timeout | Error::Cancelled) => {
                let _=self.post(&json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":id}})).await;
                Err(Error::OutcomeUnknown)
            }
            _ => Err(Error::OutcomeUnknown),
        }
    }

    pub async fn shutdown(&mut self) -> Result<(), Error> {
        if self.initialized && self.session.is_some() {
            let resp = self
                .request(Method::DELETE)
                .send()
                .await
                .map_err(transport_error)?;
            if !resp.status().is_success()
                && !matches!(
                    resp.status(),
                    StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
                )
            {
                return Err(Error::Http(resp.status().as_u16()));
            }
        }
        self.closed = true;
        self.session = None;
        self.initialized = false;
        self.catalog.clear();
        Ok(())
    }

    async fn result(&mut self, mut response: Response, id: &str) -> Result<Value, Error> {
        if !response.status().is_success() {
            if response.status() == StatusCode::NOT_FOUND && self.session.is_some() {
                self.session = None;
                self.initialized = false;
                self.catalog.clear();
            }
            return Err(Error::Http(response.status().as_u16()));
        }
        let mime = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        if mime.eq_ignore_ascii_case("application/json") {
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
                if chunk.len() > self.limits.frame_bytes - bytes.len() {
                    return Err(Error::Limit);
                }
                bytes.extend_from_slice(&chunk);
            }
            return rpc_result(
                tenon_protocol::json::parse_strict(&bytes).map_err(|_| Error::Frame)?,
                id,
            );
        }
        if !mime.eq_ignore_ascii_case("text/event-stream") {
            return Err(Error::Protocol);
        }
        let mut sse = super::sse::Decoder::new(self.limits.frame_bytes);
        let mut total = 0usize;
        while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
            total = total.checked_add(chunk.len()).ok_or(Error::Limit)?;
            if total > self.limits.catalog_bytes {
                return Err(Error::Limit);
            }
            for byte in chunk {
                let Some(message) = sse.push(byte)? else {
                    continue;
                };
                if message["jsonrpc"] != "2.0" {
                    return Err(Error::Protocol);
                }
                if let Some(method) = message.get("method").and_then(Value::as_str) {
                    if let Some(peer_id) = message.get("id") {
                        let answer = if method == "ping" {
                            json!({"jsonrpc":"2.0","id":peer_id,"result":{}})
                        } else {
                            wire::fault(peer_id.clone(), -32601, "Method not found")
                        };
                        let reply = self.post(&answer).await?;
                        if reply.status() != StatusCode::ACCEPTED {
                            return Err(Error::Protocol);
                        }
                    } else if method == "notifications/tools/list_changed" {
                        self.epoch = self.epoch.checked_add(1).ok_or(Error::Limit)?;
                    }
                } else {
                    return rpc_result(message, id);
                }
            }
        }
        Err(Error::Closed)
    }
}

impl Discovery for HttpPeer {
    async fn page(&mut self, args: Value) -> Result<Value, Error> {
        let id = self.next_id()?;
        let msg = json!({"jsonrpc":"2.0","id":id,"method":"tools/list","params":args});
        let response = self.post(&msg).await?;
        self.result(response, &id).await
    }
    fn epoch(&self) -> u64 {
        self.epoch
    }
}

fn rpc_result(message: Value, id: &str) -> Result<Value, Error> {
    if message["jsonrpc"] != "2.0"
        || message.get("method").is_some()
        || message["id"].as_str() != Some(id)
        || message.get("error").is_some() == message.get("result").is_some()
    {
        return Err(Error::Protocol);
    }
    if let Some(e) = message.get("error") {
        return Err(Error::Peer(e["code"].as_i64().ok_or(Error::Protocol)?));
    }
    message
        .get("result")
        .filter(|v| v.is_object())
        .cloned()
        .ok_or(Error::Protocol)
}
fn transport_error(e: reqwest::Error) -> Error {
    if e.is_timeout() {
        Error::Timeout
    } else {
        Error::Closed
    }
}
