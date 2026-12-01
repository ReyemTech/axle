//! A project's autonomy status in words: its state, its holds as sentences and as chips.
//! Shared by `GET /v1/autonomy` and the web UI, so both say the same thing.

use super::limits::{self, GateVerdict};
use super::{ApiBudget, Hold, Mode, ProjectStatus};
use crate::domain::Billing;
use crate::store::AccountKey;

/// Whether autonomy acts in a project now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// `work.autonomy` is `off`.
    Off,
    /// On, and at least one live session could take an autonomous turn (or none is live).
    Running,
    /// On, but a project gate holds, or every live session's spend gate holds.
    Held,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Off => "off",
            State::Running => "running",
            State::Held => "held",
        }
    }
}

/// The mode as people say it: "off", "resume", "pick up", "chain".
pub fn mode_label(mode: Mode) -> &'static str {
    match mode {
        Mode::Off => "off",
        Mode::Resume => "resume",
        Mode::Pickup => "pick up",
        Mode::Chain => "chain",
    }
}

/// "$4.10" for micro-dollars.
pub fn usd(micros: f64) -> String {
    format!("${:.2}", micros / 1_000_000.0)
}

impl ProjectStatus {
    pub fn state(&self) -> State {
        if self.mode == Mode::Off {
            return State::Off;
        }
        let all_held =
            !self.sessions.is_empty() && self.sessions.iter().all(|s| s.verdict.holds());
        if !self.holds.is_empty() || all_held {
            State::Held
        } else {
            State::Running
        }
    }

    /// Every hold in words: the project's gates first, then each distinct spend-gate hold of
    /// its live sessions. Empty when autonomy is off (that is the state, not a hold).
    pub fn hold_sentences(&self) -> Vec<String> {
        if self.mode == Mode::Off {
            return Vec::new();
        }
        let mut out: Vec<String> = self.holds.iter().map(Hold::text).collect();
        for s in &self.sessions {
            if let GateVerdict::Hold(h) = &s.verdict {
                let t = h.text();
                if !out.contains(&t) {
                    out.push(t);
                }
            }
        }
        out
    }

    /// Why a held project is held, short enough for a chip: "Claude week 81%", "no limit
    /// reading", "quiet hours". `None` unless the state is held.
    pub fn held_short(&self) -> Option<String> {
        if self.state() != State::Held {
            return None;
        }
        if let Some(h) = self.holds.first() {
            return Some(self.short(h, None));
        }
        self.sessions.iter().find_map(|s| match &s.verdict {
            GateVerdict::Hold(h) => Some(self.short(h, s.account.as_ref())),
            GateVerdict::Ok => None,
        })
    }

    /// One chip per account with a usable reading: "Claude 5h 62% · week 81%".
    pub fn account_chips(&self) -> Vec<String> {
        self.accounts
            .iter()
            .filter(|a| !matches!(a.verdict, GateVerdict::Hold(Hold::NoReading { .. })))
            .filter_map(|a| limits::short_line(&a.limits, None))
            .collect()
    }

    /// The board-bar chip: "Autonomy: pick up · Claude 5h 62% · week 81%", or "Autonomy held
    /// · Claude week 81%"; `None` when autonomy is off.
    pub fn chip(&self) -> Option<String> {
        match self.state() {
            State::Off => None,
            State::Held => Some(format!(
                "Autonomy held · {}",
                self.held_short().unwrap_or_else(|| "see Projects".into())
            )),
            State::Running => {
                let mut parts = vec![format!("Autonomy: {}", mode_label(self.mode))];
                parts.extend(self.account_chips());
                Some(parts.join(" · "))
            }
        }
    }

    /// Whether any live session of the project bills by API key.
    pub fn has_api_sessions(&self) -> bool {
        self.sessions.iter().any(|s| s.billing == Billing::Api)
    }

    /// Whether a subscription (or unknown-billing) session has no limit reading to go by:
    /// the statusline wrapper is not installed where it runs.
    pub fn needs_readings(&self) -> bool {
        self.sessions.iter().any(|s| {
            matches!(
                s.verdict,
                GateVerdict::Hold(Hold::NoReading { .. } | Hold::UnknownBilling { .. })
            )
        })
    }

    fn short(&self, h: &Hold, account: Option<&AccountKey>) -> String {
        match h {
            Hold::Limit { label, .. } => account
                .and_then(|k| self.accounts.iter().find(|a| &a.key == k))
                .and_then(|a| limits::short_line(&a.limits, Some(self.limit_percent)))
                .unwrap_or_else(|| label.clone()),
            // Unknown billing holds for want of a reading too: one would bound it.
            Hold::NoReading { .. } | Hold::UnknownBilling { .. } => "no limit reading".into(),
            Hold::AmbiguousAccount { .. } => "account unclear".into(),
            Hold::ApiBudget { .. } | Hold::ApiBudgetAll { .. } => "API budget reached".into(),
            Hold::ApiUnpriced { .. } => "unpriced API usage".into(),
            Hold::QuietHours { .. } => "quiet hours".into(),
            Hold::WakePaused => "wake-ups paused".into(),
            other => other.text(),
        }
    }
}

/// "API budget: $4.10 of $20.00 used today, $15.90 left".
pub fn budget_line(b: &ApiBudget) -> String {
    let left = (b.limit_micros - b.spent_micros).max(0.0);
    format!(
        "API budget: {} of {} used today, {} left",
        usd(b.spent_micros),
        usd(b.limit_micros),
        usd(left)
    )
}
