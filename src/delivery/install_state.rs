//! The signed install `state` that binds a GitHub App installation to a scope on a hosted
//! (multi-scope) server: the install link carries it, GitHub hands it back to the install
//! callback, and the callback binds the installation only when the signature checks and
//! the state has not expired.
//!
//! `base64url(JSON {"s": scope, "e": unix expiry}) "." base64url(HMAC-SHA256(k, payload))`,
//! with `k` derived from `AXL_SECRET_KEY` for this use only.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use time::{Duration, OffsetDateTime};

use crate::delivery::seal::SecretKey;
use crate::domain::ScopeId;

/// How long an install link's state is accepted.
pub const INSTALL_STATE_TTL: Duration = Duration::hours(1);
const PURPOSE: &[u8] = b"axl install state v1";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StateError {
    #[error("the install state is malformed")]
    Malformed,
    #[error("the install state's signature does not match")]
    BadSignature,
    #[error("the install state has expired")]
    Expired,
}

#[derive(Serialize, Deserialize)]
struct Payload {
    s: String,
    e: i64,
}

fn mac(key: &SecretKey, payload: &str) -> Hmac<Sha256> {
    let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(&key.derive(PURPOSE))
        .expect("HMAC takes a key of any length");
    mac.update(payload.as_bytes());
    mac
}

/// A state naming `scope`, valid for `INSTALL_STATE_TTL` from `now`.
pub fn sign(key: &SecretKey, scope: ScopeId, now: OffsetDateTime) -> String {
    let payload = Payload {
        s: scope.to_string(),
        e: (now + INSTALL_STATE_TTL).unix_timestamp(),
    };
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).expect("serializes"));
    let sig = URL_SAFE_NO_PAD.encode(mac(key, &payload).finalize().into_bytes());
    format!("{payload}.{sig}")
}

/// The scope `state` names, once its signature checks (in constant time) and it has not
/// expired at `now`.
pub fn verify(key: &SecretKey, state: &str, now: OffsetDateTime) -> Result<ScopeId, StateError> {
    let (payload, sig) = state.trim().split_once('.').ok_or(StateError::Malformed)?;
    let sig = URL_SAFE_NO_PAD
        .decode(sig)
        .map_err(|_| StateError::Malformed)?;
    mac(key, payload)
        .verify_slice(&sig)
        .map_err(|_| StateError::BadSignature)?;
    let bytes = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| StateError::Malformed)?;
    let p: Payload = serde_json::from_slice(&bytes).map_err(|_| StateError::Malformed)?;
    if now.unix_timestamp() >= p.e {
        return Err(StateError::Expired);
    }
    p.s.parse().map_err(|_| StateError::Malformed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;
    use time::macros::datetime;

    const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);

    fn key(byte: u8) -> SecretKey {
        SecretKey::from_base64(&STANDARD.encode([byte; 32])).unwrap()
    }

    #[test]
    fn sign_verify_round_trip() {
        let scope = ScopeId::new();
        let state = sign(&key(1), scope, T0);
        assert_eq!(
            verify(&key(1), &state, T0 + Duration::minutes(59)),
            Ok(scope)
        );
    }

    #[test]
    fn expired_state_refused() {
        let state = sign(&key(1), ScopeId::new(), T0);
        assert_eq!(
            verify(&key(1), &state, T0 + Duration::minutes(61)),
            Err(StateError::Expired)
        );
    }

    #[test]
    fn tampered_state_refused() {
        let state = sign(&key(1), ScopeId::new(), T0);
        let (payload, sig) = state.split_once('.').unwrap();
        let other = sign(&key(1), ScopeId::new(), T0);
        let other_payload = other.split_once('.').unwrap().0;
        assert_ne!(payload, other_payload);
        assert_eq!(
            verify(&key(1), &format!("{other_payload}.{sig}"), T0),
            Err(StateError::BadSignature)
        );
        assert_eq!(verify(&key(1), "x", T0), Err(StateError::Malformed));
        assert_eq!(
            verify(&key(1), &format!("{payload}.!!"), T0),
            Err(StateError::Malformed)
        );
    }

    #[test]
    fn other_key_refused() {
        let state = sign(&key(1), ScopeId::new(), T0);
        assert_eq!(verify(&key(2), &state, T0), Err(StateError::BadSignature));
    }
}
