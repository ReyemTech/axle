//! Normalized stop observations, window cooldowns, and owner-cancellable reset waits.

use time::OffsetDateTime;

use crate::domain::SessionId;

/// The ID of one stop is deterministic for a session, window, model, and reset generation.
/// Replaying the same hook event therefore cannot extend its cooldown or duplicate its wait.
pub fn stop_id(
    session: SessionId,
    chain_id: &str,
    reset: Option<OffsetDateTime>,
    observed_at: OffsetDateTime,
) -> String {
    use sha2::Digest;
    let mut hash = sha2::Sha256::new();
    hash.update(session.to_string().as_bytes());
    hash.update(chain_id.as_bytes());
    match reset {
        Some(at) => hash.update(at.unix_timestamp_nanos().to_be_bytes()),
        None => hash.update((observed_at.unix_timestamp() / (5 * 60 * 60)).to_be_bytes()),
    }
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}
