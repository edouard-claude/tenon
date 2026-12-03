//! Authenticated keyset cursors, bound to an actor and the collection's effective filter.
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use tenon_core::PrincipalId;

fn mac(key: &[u8], actor: &PrincipalId, scope: &str, last: &str) -> Hmac<Sha256> {
    let mut sig = Hmac::new_from_slice(key).expect("SHA256 key");
    for item in ["tenon/list/v1", actor.as_str(), scope, last] {
        sig.update(item.as_bytes());
        sig.update(&[0]);
    }
    sig
}
pub fn encode(key: &[u8], actor: &PrincipalId, scope: &str, last: &str) -> String {
    let mut bytes = last.as_bytes().to_vec();
    bytes.extend_from_slice(&mac(key, actor, scope, last).finalize().into_bytes());
    URL_SAFE_NO_PAD.encode(bytes)
}
pub fn decode(key: &[u8], actor: &PrincipalId, scope: &str, cursor: &str) -> Option<String> {
    if cursor.len() > 512 {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(cursor).ok()?;
    let (name, tag) = bytes.split_at(bytes.len().checked_sub(32)?);
    let last = std::str::from_utf8(name).ok()?;
    mac(key, actor, scope, last).verify_slice(tag).ok()?;
    Some(last.to_owned())
}
