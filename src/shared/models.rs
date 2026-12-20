//! The models a harness reports it can run (`work.planning_model`'s "best"): stored on the
//! reporting agent (`agents.models`), read back newest per host and harness.

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// The most models one report keeps.
pub const MAX_REPORTED_MODELS: usize = 50;
/// The longest model id or name a report keeps.
pub const MAX_MODEL_TEXT: usize = 100;

/// One model a harness can run: Codex's `model/list` entry (`id` is its model slug) or
/// Claude Code's (`id` is the alias the Agent tool takes, `resolved` the model it maps to).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportedModel {
    pub id: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<String>,
    #[serde(default)]
    pub is_default: bool,
}

impl ReportedModel {
    /// Whether it is fit to store: a one-word id and short texts, none with control
    /// characters (they are shown in the UI and named to agents).
    pub fn valid(&self) -> bool {
        let short =
            |s: &str| s.chars().count() <= MAX_MODEL_TEXT && !s.chars().any(char::is_control);
        !self.id.is_empty()
            && short(&self.id)
            && !self.id.chars().any(|c| c.is_whitespace() || c == '`')
            && short(&self.display_name)
            && self.resolved.as_deref().is_none_or(short)
    }
}

/// The newest models reported for one host and harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessModels {
    pub host: String,
    pub harness: String,
    pub models: Vec<ReportedModel>,
    pub reported_at: OffsetDateTime,
}
