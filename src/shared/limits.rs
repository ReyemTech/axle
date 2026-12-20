//! The usage-warning view the server sends and the hook and bridge show.

use time::OffsetDateTime;

/// A fresh subscription window, including low readings for threshold rearming.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UsageWarningWindow {
    pub kind: WindowKind,
    pub used_percent: u32,
    pub observed_at: OffsetDateTime,
    pub resets_at: Option<OffsetDateTime>,
    pub reset_local_time: Option<String>,
    pub above_threshold: bool,
    pub crossing_id: String,
}

/// Safe usage state for one unambiguous account. The account reference is never returned.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct UsageWarningSnapshot {
    pub label: String,
    pub threshold_percent: u32,
    pub windows: Vec<UsageWarningWindow>,
}

/// A window by its length (never by its position: Codex's `primary` can be the weekly one).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowKind {
    FiveHour,
    Weekly,
    /// Another length, in minutes: stored and shown, not gated.
    Other(i64),
}

impl WindowKind {
    pub fn gated(self) -> bool {
        matches!(self, WindowKind::FiveHour | WindowKind::Weekly)
    }

    /// "5h", "week", or the length ("1d", "2h", "45m").
    pub fn label(self) -> String {
        match self {
            WindowKind::FiveHour => "5h".into(),
            WindowKind::Weekly => "week".into(),
            WindowKind::Other(m) if m > 0 && m % 1440 == 0 => format!("{}d", m / 1440),
            WindowKind::Other(m) if m > 0 && m % 60 == 0 => format!("{}h", m / 60),
            WindowKind::Other(m) => format!("{m}m"),
        }
    }
}
