//! The agent instructions a session receives (`service::context` composes them).

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The most UTF-8 bytes the composed text may hold. Two full layers and their headings fit;
/// the hook refuses a longer text from the server or its cache.
pub const MAX_COMPOSED: usize = 8_192;

/// What a session receives: the composed instructions (blank for none) and their digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Context {
    pub instructions: String,
    pub bundle_rev: String,
}

/// The digest that names `instructions`: the first 16 hex characters of its SHA-256.
pub fn rev(instructions: &str) -> String {
    Sha256::digest(instructions.as_bytes())[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
