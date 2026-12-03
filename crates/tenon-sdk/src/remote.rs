use super::{Counter, Error, Event, Result, RunId};
use reqwest::{Client, RequestBuilder, Response, Url, header};
use serde::{Serialize, de::DeserializeOwned};
use std::time::Duration;
use tenon_network::{Network, loopback_host, pinned_client};

const LIMIT: usize = 4 << 20;

pub(super) struct Remote {
    origin: Url,
    token: header::HeaderValue,
    client: Client,
}
impl Remote {
    pub async fn new(origin: &str, token: &str) -> Result<Self> {
        let mut origin = Url::parse(origin).map_err(|_| Error::Protocol)?;
        if origin.path() != "/"
            || origin.query().is_some()
            || origin.fragment().is_some()
            || !(22..=512).contains(&token.len())
        {
            return Err(Error::Protocol);
        }
        let network = if loopback_host(origin.host_str().ok_or(Error::Protocol)?) {
            Network::Loopback
        } else {
            Network::PublicHttps
        };
        let client = pinned_client(&origin, network, Duration::from_secs(70))
            .await
            .map_err(|_| Error::Unavailable)?;
        origin.set_path("/v1/");
        let mut token = header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| Error::Protocol)?;
        token.set_sensitive(true);
        Ok(Self {
            origin,
            client,
            token,
        })
    }
    fn url(&self, path: &str) -> Result<Url> {
        self.origin.join(path).map_err(|_| Error::Protocol)
    }
    async fn send(&self, request: RequestBuilder) -> Result<Response> {
        let response = request
            .header(header::AUTHORIZATION, self.token.clone())
            .send()
            .await
            .map_err(|_| Error::Unavailable)?;
        let status = response.status();
        if !status.is_success() {
            #[derive(serde::Deserialize)]
            struct Problem {
                code: String,
            }
            let error: Problem = decode(response).await?;
            return Err(Error::Service {
                status: status.as_u16(),
                code: error.code,
            });
        }
        Ok(response)
    }
    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        decode(self.send(self.client.get(self.url(path)?)).await?).await
    }
    pub async fn snapshot(&self, path: &str) -> Result<super::management::Snapshot> {
        self.snapshot_request(self.client.get(self.url(path)?))
            .await
    }
    pub async fn put(
        &self,
        path: &str,
        expected: Option<&str>,
        key: &str,
        body: &serde_json::Value,
    ) -> Result<super::management::Snapshot> {
        let mut req = self
            .client
            .put(self.url(path)?)
            .header("idempotency-key", key)
            .header(header::CONTENT_TYPE, "application/json");
        req = match expected {
            Some(tag) => req.header(header::IF_MATCH, format!("\"{tag}\"")),
            None => req.header(header::IF_NONE_MATCH, "*"),
        };
        self.snapshot_request(req.body(serde_json::to_vec(body).map_err(|_| Error::Protocol)?))
            .await
    }
    pub async fn post_snapshot(
        &self,
        path: &str,
        expected: &str,
        key: &str,
        body: &serde_json::Value,
    ) -> Result<super::management::Snapshot> {
        let request = self
            .client
            .post(self.url(path)?)
            .header("idempotency-key", key)
            .header(header::IF_MATCH, format!("\"{expected}\""))
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(body).map_err(|_| Error::Protocol)?);
        self.snapshot_request(request).await
    }
    async fn snapshot_request(&self, req: RequestBuilder) -> Result<super::management::Snapshot> {
        let reply = self.send(req).await?;
        let revision = reply
            .headers()
            .get(header::ETAG)
            .and_then(|t| t.to_str().ok())
            .and_then(|s| s.strip_prefix('"')?.strip_suffix('"'))
            .filter(|s| super::management::valid_revision(s))
            .ok_or(Error::Protocol)?
            .to_owned();
        Ok(super::management::Snapshot {
            revision,
            body: decode(reply).await?,
        })
    }
    pub async fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        req: &impl Serialize,
        key: &str,
    ) -> Result<T> {
        let bytes = serde_json::to_vec(req).map_err(|_| Error::Protocol)?;
        let request = self
            .client
            .post(self.url(path)?)
            .header("idempotency-key", key)
            .header(header::CONTENT_TYPE, "application/json")
            .body(bytes);
        decode(self.send(request).await?).await
    }
    pub async fn events(&self, id: &RunId, after: Counter) -> Result<Frames> {
        let req = self
            .client
            .get(self.url(&format!("runs/{}/events", id.as_str()))?)
            .header(header::ACCEPT, "text/event-stream")
            .header("last-event-id", after.get().to_string());
        let response = self.send(req).await?;
        if !response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.split(';').next() == Some("text/event-stream"))
        {
            return Err(Error::Protocol);
        }
        Ok(Frames {
            response,
            buffer: Vec::new(),
            offset: 0,
        })
    }
}
async fn decode<T: DeserializeOwned>(mut response: Response) -> Result<T> {
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Error::Unavailable)? {
        if chunk.len() > LIMIT - data.len() {
            return Err(Error::Protocol);
        }
        data.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&data).map_err(|_| Error::Protocol)
}

pub(super) struct Frames {
    response: Response,
    buffer: Vec<u8>,
    offset: usize,
}
impl Frames {
    pub async fn next(&mut self) -> Result<Option<Event>> {
        let mut data = String::new();
        let mut kind = None;
        let mut id = None;
        let mut size = 0usize;
        loop {
            if let Some(end) = self.buffer[self.offset..].iter().position(|b| *b == b'\n') {
                let bytes = &self.buffer[self.offset..self.offset + end];
                self.offset += end + 1;
                let line = std::str::from_utf8(bytes.strip_suffix(b"\r").unwrap_or(bytes))
                    .map_err(|_| Error::Protocol)?;
                if line.is_empty() {
                    if let Some(seq) = id.take() {
                        let event: Event =
                            serde_json::from_str(&data).map_err(|_| Error::Protocol)?;
                        if Some(&event.kind) != kind.as_ref() || event.seq != seq {
                            return Err(Error::Protocol);
                        }
                        return Ok(Some(event));
                    }
                    // Comments and transient display frames never advance the cursor.
                    data.clear();
                    kind = None;
                    size = 0;
                    continue;
                }
                size += line.len() + 1;
                if size > LIMIT {
                    return Err(Error::Protocol);
                }
                let (key, value) = line.split_once(':').unwrap_or((line, ""));
                let value = value.strip_prefix(' ').unwrap_or(value);
                match key {
                    "data" => {
                        data.push_str(value);
                        data.push('\n');
                    }
                    "id" => {
                        id = Some(Counter::try_from(value.to_owned()).map_err(|_| Error::Protocol)?)
                    }
                    "event" => kind = Some(value.to_owned()),
                    _ => {}
                }
            } else {
                self.buffer.drain(..self.offset);
                self.offset = 0;
                let Some(chunk) = self
                    .response
                    .chunk()
                    .await
                    .map_err(|_| Error::Unavailable)?
                else {
                    return Ok(None);
                };
                if chunk.len() > LIMIT - self.buffer.len() {
                    return Err(Error::Protocol);
                }
                self.buffer.extend_from_slice(&chunk);
            }
        }
    }
}
