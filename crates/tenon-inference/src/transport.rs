use crate::{Completion, Failure, FailureClass, Limits, Request, stream::Decoder, validate_tools};
use reqwest::{
    Client, Url,
    header::{self, HeaderValue},
    redirect::Policy,
};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Endpoint {
    OpenRouter,
    Mlx,
}

pub struct InferenceClient {
    kind: Endpoint,
    endpoint: Url,
    model: String,
    tools_enabled: bool,
    limits: Limits,
}

impl InferenceClient {
    /// `base` includes the configured API prefix, for example `http://127.0.0.1:8080/v1`.
    pub fn new(
        kind: Endpoint,
        base: &str,
        model: &str,
        tools_enabled: bool,
        limits: Limits,
    ) -> Result<Self, Failure> {
        let invalid = || Failure::new(FailureClass::InvalidRequest, "invalid inference profile");
        let mut endpoint = Url::parse(base).map_err(|_| invalid())?;
        let host = endpoint.host_str().ok_or_else(invalid)?;
        if !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
            || model.trim().is_empty()
            || limits.request_bytes == 0
            || limits.response_bytes == 0
            || limits.frame_bytes == 0
            || limits.timeout.is_zero()
        {
            return Err(invalid());
        }
        match kind {
            Endpoint::OpenRouter if endpoint.scheme() != "https" => return Err(invalid()),
            Endpoint::Mlx
                if !matches!(endpoint.scheme(), "https" | "http") || !loopback_host(host) =>
            {
                return Err(invalid());
            }
            _ => {}
        }
        endpoint
            .path_segments_mut()
            .map_err(|_| invalid())?
            .pop_if_empty()
            .extend(["chat", "completions"]);
        Ok(Self {
            kind,
            endpoint,
            model: model.to_owned(),
            tools_enabled,
            limits,
        })
    }

    pub async fn complete<F: FnMut(&str)>(
        &self,
        request: &Request,
        bearer: Option<&str>,
        on_text: F,
    ) -> Result<Completion, Failure> {
        if request.messages.is_empty()
            || request.max_output_tokens == 0
            || (!self.tools_enabled && !request.tools.is_empty())
        {
            return Err(Failure::new(
                FailureClass::InvalidRequest,
                "request exceeds profile capabilities",
            ));
        }
        let body = crate::request::encode(&self.model, request, self.limits.request_bytes)?;
        let validators = validate_tools(&request.tools)?;
        let token = match (self.kind, bearer) {
            (Endpoint::Mlx, None) => None,
            (Endpoint::OpenRouter, Some(token)) if !token.trim().is_empty() => {
                let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
                    .map_err(|_| Failure::new(FailureClass::Denied, "invalid bearer credential"))?;
                value.set_sensitive(true);
                Some(value)
            }
            _ => {
                return Err(Failure::new(
                    FailureClass::Denied,
                    "credential does not match profile",
                ));
            }
        };
        let started = std::time::Instant::now();
        let client = self.client().await?;
        let remaining = self
            .limits
            .timeout
            .checked_sub(started.elapsed())
            .ok_or_else(|| Failure::new(FailureClass::Timeout, "connection deadline elapsed"))?;
        let mut post = client
            .post(self.endpoint.clone())
            .timeout(remaining)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "text/event-stream")
            .body(body);
        if let Some(token) = token {
            post = post.header(header::AUTHORIZATION, token);
        }
        let mut response = post.send().await.map_err(|e| {
            if e.is_timeout() && e.is_connect() {
                Failure::new(FailureClass::Timeout, "connection timed out")
            } else if e.is_connect() {
                Failure::new(FailureClass::Unavailable, "connection failed")
            } else if e.is_timeout() {
                Failure::new(FailureClass::Timeout, "request timed out").submitted()
            } else {
                Failure::new(FailureClass::OutcomeUnknown, "request interrupted").submitted()
            }
        })?;
        if !response.status().is_success() {
            return Err(status_failure(response.status().as_u16()));
        }
        if !response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| {
                ct.split(';')
                    .next()
                    .is_some_and(|v| v.trim().eq_ignore_ascii_case("text/event-stream"))
            })
        {
            return Err(Failure::protocol("expected event stream"));
        }
        let mut decoder = Decoder::new(self.limits, validators, on_text);
        while let Some(chunk) = response.chunk().await.map_err(|e| {
            if e.is_timeout() {
                Failure::new(FailureClass::Timeout, "stream timed out").submitted()
            } else {
                Failure::new(FailureClass::OutcomeUnknown, "stream interrupted").submitted()
            }
        })? {
            if decoder.feed(&chunk)? {
                return decoder.finish();
            }
        }
        Err(Failure::new(
            FailureClass::OutcomeUnknown,
            "stream ended before completion marker",
        )
        .submitted())
    }

    async fn client(&self) -> Result<Client, Failure> {
        let host = self.endpoint.host_str().expect("validated host");
        let port = self
            .endpoint
            .port_or_known_default()
            .expect("HTTP(S) endpoint");
        let mut builder = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .retry(reqwest::retry::never())
            .timeout(self.limits.timeout);
        match self.kind {
            Endpoint::Mlx if host.eq_ignore_ascii_case("localhost") => {
                builder = builder.resolve(host, SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port));
            }
            Endpoint::OpenRouter => {
                let host = host.trim_matches(['[', ']']);
                let addrs: Vec<_> = match host.parse::<IpAddr>() {
                    Ok(ip) => vec![SocketAddr::new(ip, port)],
                    Err(_) => tokio::time::timeout(
                        self.limits.timeout,
                        tokio::net::lookup_host((host, port)),
                    )
                    .await
                    .map_err(|_| Failure::new(FailureClass::Timeout, "DNS lookup timed out"))?
                    .map_err(|_| Failure::new(FailureClass::Unavailable, "DNS lookup failed"))?
                    .collect(),
                };
                if addrs.is_empty() || addrs.iter().any(|addr| !public_ip(addr.ip())) {
                    return Err(Failure::new(
                        FailureClass::Denied,
                        "destination is outside the remote network profile",
                    ));
                }
                builder = builder.resolve_to_addrs(host, &addrs);
            }
            _ => {}
        }
        builder
            .build()
            .map_err(|_| Failure::new(FailureClass::Unavailable, "HTTP client unavailable"))
    }
}

fn loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_documentation()
                && a != 0
                && a < 224
                && !(a == 100 && (64..128).contains(&b))
                && !(a == 198 && (b == 18 || b == 19))
                && !(a == 192 && (b == 0 && c == 0 || b == 88 && c == 99))
        }
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            // Global unicast only, excluding transition, documentation and special-use prefixes.
            a >> 13 == 1
                && a != 0x2002
                && !(a == 0x2001 && (b < 0x200 || b == 0xdb8))
                && !(a == 0x3fff && b < 0x1000)
        }
    }
}

pub(crate) fn status_failure(code: u16) -> Failure {
    let class = match code {
        400 | 404 | 413 | 422 => FailureClass::InvalidRequest,
        401 | 403 => FailureClass::Denied,
        408 | 504 => FailureClass::Timeout,
        429 => FailureClass::Throttled,
        500..=599 => FailureClass::Unavailable,
        _ => FailureClass::ProtocolError,
    };
    let failure = Failure::new(class, "inference service rejected the request");
    if code == 408 || code >= 500 {
        failure.submitted()
    } else {
        failure
    }
}
