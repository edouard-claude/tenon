use super::{Api, ApiError, denied, invalid, single, unauthenticated, unavailable};
use axum::{
    extract::Request,
    http::{HeaderMap, HeaderName, HeaderValue, Method, header},
    response::{IntoResponse, Redirect, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;

const LOGIN_TTL: Duration = Duration::from_secs(300);
const SESSION_TTL: Duration = Duration::from_secs(3600);
type DigestKey = [u8; 32];

#[derive(Clone)]
pub(super) struct Session {
    key: DigestKey,
    pub(super) csrf: String,
    expires: Instant,
    pub(super) navigation: super::web::Navigation,
}

#[derive(Default)]
pub(super) struct Sessions {
    pending: HashMap<DigestKey, Session>,
    active: HashMap<DigestKey, Session>,
}

pub(super) fn random() -> Result<String, ApiError> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|_| unavailable())?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}
fn invalid_csrf() -> ApiError {
    ApiError(
        axum::http::StatusCode::FORBIDDEN,
        "denied",
        "The form token or browser session is invalid or expired",
    )
}
fn equal(left: &str, right: &str) -> bool {
    bool::from(left.as_bytes().ct_eq(right.as_bytes()))
}
fn issue(
    table: &mut HashMap<DigestKey, Session>,
    ttl: Duration,
) -> Result<(String, Session), ApiError> {
    let now = Instant::now();
    table.retain(|_, session| session.expires > now);
    if table.len() >= 128 {
        return Err(unavailable());
    }
    let secret = random()?;
    let key = Sha256::digest(secret.as_bytes()).into();
    let entry = Session {
        key,
        csrf: random()?,
        expires: now + ttl,
        navigation: Default::default(),
    };
    table.insert(key, entry.clone());
    Ok((secret, entry))
}

impl Api {
    fn cookie_name(&self, pending: bool) -> String {
        format!(
            "{}tenon_{}_{}",
            if self.0.scheme == "https" {
                "__Host-"
            } else {
                ""
            },
            if pending { "login" } else { "session" },
            self.0.port
        )
    }
    fn cookie(&self, pending: bool, secret: &str, ttl: Duration) -> Result<HeaderValue, ApiError> {
        HeaderValue::from_str(&format!(
            "{}={secret}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}{}",
            self.cookie_name(pending),
            ttl.as_secs(),
            if self.0.scheme == "https" {
                "; Secure"
            } else {
                ""
            }
        ))
        .map_err(|_| unavailable())
    }
    fn cookie_key(
        &self,
        headers: &HeaderMap,
        pending: bool,
    ) -> Result<Option<DigestKey>, ApiError> {
        let name = self.cookie_name(pending);
        let raw = single(headers, &header::COOKIE)?.unwrap_or("");
        let mut values = raw
            .split(';')
            .filter_map(|pair| pair.trim().split_once('='))
            .filter(|(k, _)| *k == name);
        let first = values.next();
        if values.next().is_some() {
            return Err(invalid());
        }
        Ok(first
            .filter(|(_, s)| s.len() == 43)
            .map(|(_, s)| Sha256::digest(s.as_bytes()).into()))
    }
    pub(super) fn login_form(
        &self,
        headers: &HeaderMap,
    ) -> Result<(HeaderValue, String), ApiError> {
        let previous = self.cookie_key(headers, true)?;
        let mut sessions = self.0.sessions.lock().map_err(|_| unavailable())?;
        if let Some(key) = previous {
            sessions.pending.remove(&key);
        }
        let (secret, pending) = issue(&mut sessions.pending, LOGIN_TTL)?;
        Ok((self.cookie(true, &secret, LOGIN_TTL)?, pending.csrf))
    }
    pub(super) async fn login(
        &self,
        headers: &HeaderMap,
        csrf: &str,
        token: &str,
    ) -> Result<Response, ApiError> {
        let key = self.cookie_key(headers, true)?.ok_or_else(invalid_csrf)?;
        let old = self.cookie_key(headers, false)?;
        {
            let mut sessions = self.0.sessions.lock().map_err(|_| unavailable())?;
            let pending = sessions.pending.remove(&key).ok_or_else(invalid_csrf)?;
            if pending.expires <= Instant::now() || !equal(&pending.csrf, csrf) {
                return Err(invalid_csrf());
            }
        }
        let origin = single(headers, &header::ORIGIN)?
            .ok_or_else(denied)?
            .to_owned();
        let code = token.to_owned();
        let home = self.0.home.clone();
        let principal = self.0.principal.clone();
        if !tokio::task::spawn_blocking(move || {
            crate::auth::consume(&home, &principal, &origin, &code)
        })
        .await
        .map_err(|_| unavailable())?
        .map_err(|_| unavailable())?
        {
            return Err(unauthenticated());
        }
        let mut sessions = self.0.sessions.lock().map_err(|_| unavailable())?;
        if let Some(key) = old {
            sessions.active.remove(&key);
        }
        let (secret, _) = issue(&mut sessions.active, SESSION_TTL)?;
        let mut response = Redirect::to("/sessions").into_response();
        response
            .headers_mut()
            .append(header::SET_COOKIE, self.cookie(true, "", Duration::ZERO)?);
        response.headers_mut().append(
            header::SET_COOKIE,
            self.cookie(false, &secret, SESSION_TTL)?,
        );
        Ok(response)
    }
    pub(super) fn require_current(&self, session: &Session, csrf: &str) -> Result<(), ApiError> {
        let sessions = self.0.sessions.lock().map_err(|_| unavailable())?;
        if !sessions.active.contains_key(&session.key)
            || session.expires <= Instant::now()
            || !equal(&session.csrf, csrf)
        {
            return Err(invalid_csrf());
        }
        Ok(())
    }
    pub(super) fn logout(&self, session: &Session, csrf: &str) -> Result<Response, ApiError> {
        self.require_current(session, csrf)?;
        self.0
            .sessions
            .lock()
            .map_err(|_| unavailable())?
            .active
            .remove(&session.key);
        let mut response = Redirect::to("/login").into_response();
        response
            .headers_mut()
            .append(header::SET_COOKIE, self.cookie(false, "", Duration::ZERO)?);
        Ok(response)
    }
    pub(super) fn valid_token(&self, token: &str) -> bool {
        let digest: DigestKey = Sha256::digest(token.as_bytes()).into();
        bool::from(digest.ct_eq(&self.0.token_hash))
    }

    pub(super) async fn authenticate(
        &self,
        request: &mut Request,
    ) -> Result<Option<Response>, ApiError> {
        self.check_origin(request)?;
        let headers = request.headers();
        let auth = single(headers, &header::AUTHORIZATION)?;
        let path = request.uri().path();
        let public = path == "/login" || super::web::asset_path(path);
        let api = path.starts_with("/v1/");
        let mutation = !matches!(
            *request.method(),
            Method::GET | Method::HEAD | Method::OPTIONS
        );
        let mcp = path == "/v1/mcp"
            && (!matches!(*request.method(), Method::GET | Method::HEAD)
                || mcp_stream_headers(headers));
        if let Some(auth) = auth {
            if headers.contains_key(header::COOKIE) {
                return Err(invalid());
            }
            let (scheme, token) = auth.split_once(' ').ok_or_else(unauthenticated)?;
            if !api || !scheme.eq_ignore_ascii_case("Bearer") || token.len() > 512 {
                return Err(unauthenticated());
            }
            let binding: [u8; 32] = Sha256::digest(token.as_bytes()).into();
            let mut mcp_writer = true;
            if !self.valid_token(token) {
                let host = single(headers, &header::HOST)?.ok_or_else(denied)?;
                let cred = crate::auth::tokens::Credential::new(
                    token,
                    &format!("{}://{host}", self.0.scheme),
                );
                let check = cred.clone();
                let home = self.0.home.clone();
                let owner = self.0.principal.clone();
                let authority = tokio::task::spawn_blocking(move || check.authority(&home, &owner))
                    .await
                    .map_err(|_| unavailable())?
                    .map_err(|_| unavailable())?
                    .ok_or_else(unauthenticated)?;
                mcp_writer = authority.role == tenon_runtime::runs::Role::Operator;
                if !mcp && !super::runs::scope_allows(request.method(), path, authority.role) {
                    return Err(ApiError(
                        axum::http::StatusCode::FORBIDDEN,
                        "denied",
                        "Credential is outside its scope",
                    ));
                }
                request.extensions_mut().insert(cred);
            }
            if mcp {
                request
                    .extensions_mut()
                    .insert(tenon_mcp::http::HostIdentity {
                        principal: self.0.principal.clone(),
                        credential: binding,
                        can_write: mcp_writer,
                    });
            }
            return Ok(None);
        }
        if mcp {
            return Err(unauthenticated());
        }
        if mutation && single(headers, &header::ORIGIN)?.is_none() {
            return Err(denied());
        }
        if public {
            return Ok(None);
        }
        let key = self.cookie_key(headers, false)?;
        let sessions = self.0.sessions.lock().map_err(|_| unavailable())?;
        let session = key
            .and_then(|key| sessions.active.get(&key))
            .filter(|s| s.expires > Instant::now())
            .cloned();
        drop(sessions);
        match session {
            Some(session) => {
                if api && mutation {
                    let csrf = single(headers, &HeaderName::from_static("x-csrf-token"))?
                        .ok_or_else(invalid_csrf)?;
                    self.require_current(&session, csrf)?;
                }
                request.extensions_mut().insert(session);
                Ok(None)
            }
            None if !api && !mutation => Ok(Some(Redirect::to("/login").into_response())),
            None => Err(unauthenticated()),
        }
    }
}

pub(super) fn mcp_stream_headers(headers: &axum::http::HeaderMap) -> bool {
    headers.contains_key("mcp-session-id")
        || headers.contains_key("mcp-protocol-version")
        || headers
            .get_all(header::ACCEPT)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .any(|value| {
                value.split(',').any(|media| {
                    media
                        .split(';')
                        .next()
                        .is_some_and(|ty| ty.trim().eq_ignore_ascii_case("text/event-stream"))
                })
            })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn expired_entries_do_not_consume_session_capacity() {
        let mut table = HashMap::new();
        let (_, expired) = issue(&mut table, Duration::ZERO).ok().unwrap();
        for _ in 0..128 {
            issue(&mut table, SESSION_TTL).ok().unwrap();
        }
        assert!(!table.contains_key(&expired.key));
        assert!(matches!(
            issue(&mut table, SESSION_TTL),
            Err(ApiError(axum::http::StatusCode::SERVICE_UNAVAILABLE, ..))
        ));
    }
}
