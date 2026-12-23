//! Bearer tokens (spec §7): one per host / harness, stored as SHA-256 hashes, revocable
//! individually, with a last-used time (stamped at most every `STAMP_EVERY` per token).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};

use crate::clock::Clock;
use crate::domain::{ScopeId, ScopeInfo, TokenId, TokenInfo};
use crate::store::{OperatorToken, Store, StoreError, VerifiedToken};

/// Every token's plaintext starts with this, so leaked tokens are recognisable.
pub const TOKEN_PREFIX: &str = "axl_";

/// Random bytes per token (256 bits).
const TOKEN_BYTES: usize = 32;

/// Shortest gap between two `last_used_at` stamps of one token from this process. The value
/// is only displayed (CLI, UI, archive), so minutes of lag cost nothing.
pub const STAMP_EVERY: Duration = Duration::minutes(5);
/// Most tokens whose last stamp is remembered; past it the memory is cleared (which only
/// costs a stamp per token).
const STAMPS_MAX: usize = 4096;

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("a token label must not be empty")]
    EmptyLabel,
    #[error("no system randomness available: {0}")]
    Random(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

pub struct AuthService {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    /// When this process last stamped each token's `last_used_at`.
    stamped: Mutex<HashMap<TokenId, OffsetDateTime>>,
}

impl AuthService {
    pub fn new(store: Arc<dyn Store>, clock: Arc<dyn Clock>) -> Self {
        Self {
            store,
            clock,
            stamped: Mutex::new(HashMap::new()),
        }
    }

    /// Creates a token and returns its id and plaintext. The plaintext is never stored:
    /// this is the only time it is available.
    pub async fn create(&self, label: &str) -> Result<(TokenId, String), AuthError> {
        let label = label.trim();
        if label.is_empty() {
            return Err(AuthError::EmptyLabel);
        }
        let (plaintext, hash) = mint()?;
        let id = TokenId::new();
        self.store
            .insert_token(id, label, &hash, self.clock.now())
            .await?;
        Ok((id, plaintext))
    }

    /// The live token matching `plaintext`; `None` for unknown, malformed or revoked tokens
    /// (and tokens not granted this scope). The check is a read on every call, never
    /// cached, so a revocation from anywhere (the UI, `/v1`, the `axl token` CLI in another
    /// process) refuses the very next request. That the token was used at `now` is written
    /// at most every `STAMP_EVERY` per token; a failed stamp is logged, not an auth failure.
    pub async fn verify(
        &self,
        plaintext: &str,
        now: OffsetDateTime,
    ) -> Result<Option<TokenId>, AuthError> {
        if !plaintext.starts_with(TOKEN_PREFIX) {
            return Ok(None);
        }
        let Some(id) = self.store.check_token(&hash(plaintext), now).await? else {
            return Ok(None);
        };
        self.stamp(id, now).await;
        Ok(Some(id))
    }

    /// `verify`, with the active scopes the token is granted (`scopes`), its label, kind and
    /// role, from one read: what every authenticated request needs. Never cached, like
    /// `verify`.
    pub async fn verify_scoped(
        &self,
        plaintext: &str,
        now: OffsetDateTime,
    ) -> Result<Option<VerifiedToken>, AuthError> {
        if !plaintext.starts_with(TOKEN_PREFIX) {
            return Ok(None);
        }
        let Some(verified) = self.store.check_token_scopes(&hash(plaintext), now).await? else {
            return Ok(None);
        };
        self.stamp(verified.id, now).await;
        Ok(Some(verified))
    }

    /// The paired devices: every unrevoked operator token granted this scope, oldest first.
    pub async fn operator_tokens(&self) -> Result<Vec<OperatorToken>, AuthError> {
        Ok(self.store.list_operator_tokens().await?)
    }

    /// Records that `id` was used at `now`, when its stamp is due; a failure is logged.
    async fn stamp(&self, id: TokenId, now: OffsetDateTime) {
        if self.stamp_due(id, now)
            && let Err(e) = self.store.stamp_token_used(id, now).await
        {
            self.stamps().remove(&id);
            eprintln!("axl: recording the use of token {id} failed: {e}");
        }
    }

    /// Whether `id`'s last-use stamp is due at `now`; recorded as done when it is.
    fn stamp_due(&self, id: TokenId, now: OffsetDateTime) -> bool {
        let mut stamped = self.stamps();
        if stamped.get(&id).is_some_and(|t| now - *t < STAMP_EVERY) {
            return false;
        }
        if stamped.len() >= STAMPS_MAX && !stamped.contains_key(&id) {
            stamped.retain(|_, t| now - *t < STAMP_EVERY);
            if stamped.len() >= STAMPS_MAX {
                stamped.clear();
            }
        }
        stamped.insert(id, now);
        true
    }

    fn stamps(&self) -> std::sync::MutexGuard<'_, HashMap<TokenId, OffsetDateTime>> {
        self.stamped.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Revokes the token; already-revoked tokens stay revoked at their original time.
    pub async fn revoke(&self, id: TokenId) -> Result<(), AuthError> {
        Ok(self.store.revoke_token(id, self.clock.now()).await?)
    }

    pub async fn list(&self) -> Result<Vec<TokenInfo>, AuthError> {
        Ok(self.store.list_tokens().await?)
    }

    /// The active scopes the token is granted.
    pub async fn scopes(&self, id: TokenId) -> Result<Vec<ScopeInfo>, AuthError> {
        Ok(self.store.token_scopes(id).await?)
    }

    /// The active scopes of every unrevoked token `list` returns, in one read; a token with
    /// none is absent.
    pub async fn listed_scopes(
        &self,
    ) -> Result<std::collections::HashMap<TokenId, Vec<ScopeInfo>>, AuthError> {
        Ok(self.store.listed_token_scopes().await?)
    }

    /// Grants the token `scope`; `false` when it already had it.
    pub async fn grant(&self, id: TokenId, scope: ScopeId) -> Result<bool, AuthError> {
        Ok(self
            .store
            .grant_token_scope(id, scope, self.clock.now())
            .await?)
    }

    /// Takes `scope` from the token; `false` when it did not have it. Its last scope is
    /// refused (`StoreError::LastGrant`): revoke the token instead.
    pub async fn ungrant(&self, id: TokenId, scope: ScopeId) -> Result<bool, AuthError> {
        Ok(self.store.revoke_token_scope(id, scope).await?)
    }
}

/// A fresh random token: `(plaintext, hash)`. Only the hash is ever stored.
pub fn mint() -> Result<(String, String), AuthError> {
    let mut bytes = [0u8; TOKEN_BYTES];
    getrandom::fill(&mut bytes).map_err(|e| AuthError::Random(e.to_string()))?;
    let plaintext = format!("{TOKEN_PREFIX}{}", hex(&bytes));
    let hash = hash(&plaintext);
    Ok((plaintext, hash))
}

/// Hex SHA-256 of the full plaintext token (prefix included).
pub fn hash(plaintext: &str) -> String {
    hex(&Sha256::digest(plaintext.as_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_is_hex_sha256() {
        assert_eq!(
            hash("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
