//! The `axl move` archive line format: JSON lines, a manifest first. The CLI reads and
//! writes the lines; the server exports and imports the rows (`archive`, `store::archive`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// One exported row.
pub type ArchiveRow = serde_json::Map<String, serde_json::Value>;

/// The `format` every archive names.
pub const FORMAT: &str = "axle-archive";

/// Bumped when the line layout changes incompatibly.
pub const FORMAT_VERSION: u32 = 1;

/// This build's version, which an archive must match to import.
pub const AXLE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The longest line an importer accepts (a row with a large task body or message).
pub const MAX_LINE: usize = 16 * 1024 * 1024;

/// The first line of an archive.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    pub format: String,
    pub format_version: u32,
    pub axle_version: String,
    /// The source's applied migration versions, ascending.
    pub migrations: Vec<i64>,
    /// When the export started (UTC RFC 3339).
    pub created_at: String,
    /// The source backend (`sqlite` or `postgres`), for the record only.
    pub source_backend: String,
    /// Exported tables in the order their rows follow.
    pub tables: Vec<String>,
    /// Rows per exported table.
    pub counts: BTreeMap<String, u64>,
    /// The source's highest outbox seq; the target's outbox counter moves past it.
    pub outbox_seq: i64,
    /// `tokens.hash` holds each token's SHA-256 hash, so machines keep working once they
    /// point at the target. An importer that must not take credentials (a hosted service,
    /// say) can drop the `tokens` rows' hashes when this is true; nothing else depends on it.
    pub token_hashes_included: bool,
    /// Tables deliberately not in the archive, with why (rebuilt or skipped).
    pub excluded: BTreeMap<String, String>,
}

/// One archive line.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Line {
    Manifest(Manifest),
    Row { table: String, row: ArchiveRow },
    End { rows: u64 },
}
