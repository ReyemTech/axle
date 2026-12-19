//! The local review gate `whoami` returns as `review_local`: whether an agent should review
//! its own diff locally before pushing a pull request branch, and with which reviewer
//! (`review.local`, `review.local_reviewer`), given the subscription headroom of the
//! reviewer's account on the agent's host (`work.autonomy_limit_percent`, through autonomy's
//! [`limits::subscription_gate`]).
//!
//! `auto` prefers the other vendor only when it is available: this host has a usable reading
//! for its account (so it is installed and signed in here) and that reading is under the
//! limit. Otherwise it uses the agent's own vendor, which fails open: no reading allows it,
//! only a reading at the limit holds it.

use serde::{Deserialize, Serialize};
use time::{OffsetDateTime, UtcOffset};

use super::autonomy::limits::{self, GateVerdict, WindowKind};
use super::autonomy::rules::Hold;
use crate::domain::SessionId;
use crate::settings::Effective;
use crate::store::{AccountKey, AccountLimit, Store, StoreResult};

/// A local reviewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reviewer {
    Codex,
    Claude,
}

impl Reviewer {
    fn name(self) -> &'static str {
        match self {
            Reviewer::Codex => "Codex",
            Reviewer::Claude => "Claude",
        }
    }

    /// Whether `harness` reports this reviewer's account readings.
    fn harness(self, harness: &str) -> bool {
        match self {
            Reviewer::Codex => harness == "codex",
            Reviewer::Claude => matches!(harness, "claude-code" | "claude-sdk"),
        }
    }

    /// The agent's own vendor, for the two harnesses that are one.
    fn of_harness(harness: &str) -> Option<Reviewer> {
        [Reviewer::Codex, Reviewer::Claude]
            .into_iter()
            .find(|r| r.harness(harness))
    }

    fn other(self) -> Reviewer {
        match self {
            Reviewer::Codex => Reviewer::Claude,
            Reviewer::Claude => Reviewer::Codex,
        }
    }
}

/// `whoami`'s `review_local`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewLocal {
    pub allowed: bool,
    pub reason: String,
    /// `None` when not allowed.
    pub reviewer: Option<Reviewer>,
}

/// One reviewer's account, read.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Headroom {
    /// A usable reading under the limit.
    Under,
    /// No reading, or none usable now (stale, past its reset).
    NoReading,
    /// At or over the limit: why, e.g. "Codex at 83% of the 5-hour window".
    Held(String),
}

/// The inputs of [`decide`], read from settings and the store.
#[derive(Debug, Clone)]
pub struct GateInput<'a> {
    pub enabled: bool,
    /// `review.local_reviewer`: `auto`, `codex` or `claude`.
    pub choice: &'a str,
    pub limit_percent: u32,
    /// The agent's harness (`claude-code`, `codex`, …).
    pub harness: &'a str,
    /// The account the session last reported a reading for, if any.
    pub own_account: Option<&'a AccountKey>,
    /// Every stored reading of the agent's host.
    pub host_rows: &'a [AccountLimit],
    pub now: OffsetDateTime,
    pub local_offset: UtcOffset,
}

/// The gate, pure.
pub fn decide(input: &GateInput<'_>) -> ReviewLocal {
    if !input.enabled {
        return ReviewLocal {
            allowed: false,
            reason: "review.local is off".into(),
            reviewer: None,
        };
    }
    let fixed = match input.choice {
        "codex" => Some(Reviewer::Codex),
        "claude" => Some(Reviewer::Claude),
        _ => None,
    };
    if let Some(r) = fixed {
        return fail_open(r, headroom(r, input));
    }
    match Reviewer::of_harness(input.harness) {
        Some(own) => {
            let other = own.other();
            let other_room = headroom(other, input);
            if other_room == Headroom::Under {
                return allowed(other, format!("{} has headroom", other.name()));
            }
            let mut out = fail_open(own, headroom(own, input));
            let why_not = match other_room {
                Headroom::Held(why) => why,
                _ => format!("no {} usage reading on this host", other.name()),
            };
            out.reason = format!("{}; {}", out.reason, why_not);
            out
        }
        // Neither vendor is the agent's own: whichever has headroom, Codex first; failing
        // that, the first without a reading (fail open).
        None => {
            let rooms = [Reviewer::Codex, Reviewer::Claude].map(|r| (r, headroom(r, input)));
            if let Some((r, _)) = rooms.iter().find(|(_, h)| *h == Headroom::Under) {
                return allowed(*r, format!("{} has headroom", r.name()));
            }
            if let Some((r, _)) = rooms.iter().find(|(_, h)| *h == Headroom::NoReading) {
                return allowed(*r, "no usage reading".into());
            }
            held_all(rooms.into_iter().map(|(_, h)| h))
        }
    }
}

fn allowed(r: Reviewer, reason: String) -> ReviewLocal {
    ReviewLocal {
        allowed: true,
        reason,
        reviewer: Some(r),
    }
}

/// A reviewer that runs without a reading and is held only at the limit.
fn fail_open(r: Reviewer, room: Headroom) -> ReviewLocal {
    match room {
        Headroom::Under => allowed(r, format!("{} has headroom", r.name())),
        Headroom::NoReading => allowed(r, "no usage reading".into()),
        Headroom::Held(why) => ReviewLocal {
            allowed: false,
            reason: why,
            reviewer: None,
        },
    }
}

fn held_all(rooms: impl Iterator<Item = Headroom>) -> ReviewLocal {
    let reasons: Vec<String> = rooms
        .filter_map(|h| match h {
            Headroom::Held(why) => Some(why),
            _ => None,
        })
        .collect();
    ReviewLocal {
        allowed: false,
        reason: reasons.join("; "),
        reviewer: None,
    }
}

/// The reviewer's account on the host: the one the session reported when the reviewer is the
/// agent's own vendor, else the account of that vendor read most recently on the host.
fn account_rows(r: Reviewer, input: &GateInput<'_>) -> Vec<AccountLimit> {
    let key = input
        .own_account
        .filter(|k| r.harness(&k.harness))
        .cloned()
        .or_else(|| {
            input
                .host_rows
                .iter()
                .filter(|l| r.harness(&l.key.harness))
                .max_by_key(|l| l.observed_at)
                .map(|l| l.key.clone())
        });
    match key {
        Some(k) => input
            .host_rows
            .iter()
            .filter(|l| l.key == k)
            .cloned()
            .collect(),
        None => Vec::new(),
    }
}

fn headroom(r: Reviewer, input: &GateInput<'_>) -> Headroom {
    let rows = account_rows(r, input);
    if rows.is_empty() {
        return Headroom::NoReading;
    }
    match limits::subscription_gate(&rows, input.limit_percent, input.now, input.local_offset) {
        GateVerdict::Ok => Headroom::Under,
        GateVerdict::Hold(Hold::Limit { .. }) => Headroom::Held(held_reason(r, &rows, input)),
        // Stale, past its reset or no gated window: nothing to go by.
        GateVerdict::Hold(_) => Headroom::NoReading,
    }
}

/// "Codex at 83% of the 5-hour window": the fullest gated window at or over the limit.
fn held_reason(r: Reviewer, rows: &[AccountLimit], input: &GateInput<'_>) -> String {
    let limit = f64::from(input.limit_percent);
    let fullest = limits::newest(rows)
        .into_iter()
        .filter(|l| limits::classify(l.window.minutes).gated() && l.window.used_percent >= limit)
        .max_by(|a, b| a.window.used_percent.total_cmp(&b.window.used_percent));
    match fullest {
        Some(l) => {
            let window = match limits::classify(l.window.minutes) {
                WindowKind::FiveHour => "5-hour",
                _ => "weekly",
            };
            format!(
                "{} at {}% of the {window} window",
                r.name(),
                l.window.used_percent.floor() as i64
            )
        }
        None => format!("{} at its limit", r.name()),
    }
}

/// Reads the settings, the host's readings and the session's account, and decides.
pub async fn review_local(
    store: &dyn Store,
    eff: &Effective,
    harness: &str,
    host: &str,
    session: SessionId,
    now: OffsetDateTime,
    local_offset: UtcOffset,
) -> StoreResult<ReviewLocal> {
    let enabled = eff.review_local();
    if !enabled {
        return Ok(decide(&GateInput {
            enabled,
            choice: "auto",
            limit_percent: 100,
            harness,
            own_account: None,
            host_rows: &[],
            now,
            local_offset,
        }));
    }
    let host_rows = store.account_limits(Some(host)).await?;
    let own = store
        .session_accounts(&[session])
        .await?
        .into_iter()
        .next()
        .map(|(_, k)| k);
    Ok(decide(&GateInput {
        enabled,
        choice: eff.review_local_reviewer(),
        limit_percent: eff.autonomy().limit_percent,
        harness,
        own_account: own.as_ref(),
        host_rows: &host_rows,
        now,
        local_offset,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{LimitSource, LimitWindow};
    use time::Duration;
    use time::macros::datetime;

    const NOW: OffsetDateTime = datetime!(2026-12-01 12:00 UTC);

    fn reading(harness: &str, minutes: i64, used: f64) -> AccountLimit {
        AccountLimit {
            key: AccountKey {
                host: "mbp".into(),
                harness: harness.into(),
                account_ref: "default".into(),
            },
            window: LimitWindow {
                minutes,
                used_percent: used,
                resets_at: Some(NOW + Duration::hours(2)),
            },
            plan: None,
            source: LimitSource::ClaudeStatusline,
            session: None,
            observed_at: NOW - Duration::minutes(1),
            received_at: NOW - Duration::minutes(1),
        }
    }

    fn run(choice: &str, harness: &str, rows: &[AccountLimit]) -> ReviewLocal {
        decide(&GateInput {
            enabled: true,
            choice,
            limit_percent: 80,
            harness,
            own_account: None,
            host_rows: rows,
            now: NOW,
            local_offset: UtcOffset::UTC,
        })
    }

    #[test]
    fn off_is_not_allowed() {
        let out = decide(&GateInput {
            enabled: false,
            choice: "auto",
            limit_percent: 80,
            harness: "claude-code",
            own_account: None,
            host_rows: &[reading("codex", 300, 10.0)],
            now: NOW,
            local_offset: UtcOffset::UTC,
        });
        assert_eq!(
            out,
            ReviewLocal {
                allowed: false,
                reason: "review.local is off".into(),
                reviewer: None,
            }
        );
    }

    #[test]
    fn fixed_reviewer_under_the_limit_is_allowed() {
        let out = run("codex", "claude-code", &[reading("codex", 300, 40.0)]);
        assert!(out.allowed);
        assert_eq!(out.reviewer, Some(Reviewer::Codex));
        assert_eq!(out.reason, "Codex has headroom");
    }

    #[test]
    fn fixed_reviewer_at_the_limit_is_held_with_account_and_window() {
        let out = run("codex", "claude-code", &[reading("codex", 300, 83.4)]);
        assert!(!out.allowed);
        assert_eq!(out.reviewer, None);
        assert_eq!(out.reason, "Codex at 83% of the 5-hour window");
        let weekly = run("claude", "codex", &[reading("claude-code", 10080, 91.0)]);
        assert_eq!(weekly.reason, "Claude at 91% of the weekly window");
    }

    #[test]
    fn no_reading_fails_open() {
        let out = run("claude", "claude-code", &[]);
        assert!(out.allowed);
        assert_eq!(out.reviewer, Some(Reviewer::Claude));
        assert_eq!(out.reason, "no usage reading");
        // A stale reading is no reading.
        let mut stale = reading("claude-code", 300, 95.0);
        stale.observed_at = NOW - Duration::hours(1);
        let out = run("claude", "claude-code", &[stale]);
        assert!(out.allowed);
        assert_eq!(out.reason, "no usage reading");
    }

    #[test]
    fn auto_uses_the_other_vendor_when_available() {
        let rows = [
            reading("codex", 300, 20.0),
            reading("claude-code", 300, 20.0),
        ];
        let out = run("auto", "claude-code", &rows);
        assert_eq!(out.reviewer, Some(Reviewer::Codex));
        assert!(out.allowed);
        let out = run("auto", "codex", &rows);
        assert_eq!(out.reviewer, Some(Reviewer::Claude));
    }

    #[test]
    fn auto_without_another_vendor_reading_uses_its_own() {
        // Own vendor under the limit.
        let out = run("auto", "claude-code", &[reading("claude-code", 300, 20.0)]);
        assert!(out.allowed);
        assert_eq!(out.reviewer, Some(Reviewer::Claude));
        assert_eq!(
            out.reason,
            "Claude has headroom; no Codex usage reading on this host"
        );
        // No reading at all: never the other vendor; the own one fails open.
        let out = run("auto", "codex", &[]);
        assert!(out.allowed);
        assert_eq!(out.reviewer, Some(Reviewer::Codex));
    }

    #[test]
    fn auto_with_the_other_vendor_over_the_limit_falls_back() {
        let rows = [reading("codex", 300, 85.0)];
        let out = run("auto", "claude-code", &rows);
        assert!(out.allowed);
        assert_eq!(out.reviewer, Some(Reviewer::Claude));
        assert_eq!(
            out.reason,
            "no usage reading; Codex at 85% of the 5-hour window"
        );
    }

    #[test]
    fn auto_with_both_over_the_limit_is_held() {
        let rows = [
            reading("codex", 300, 85.0),
            reading("claude-code", 10080, 90.0),
        ];
        let out = run("auto", "claude-code", &rows);
        assert!(!out.allowed);
        assert_eq!(out.reviewer, None);
        assert_eq!(
            out.reason,
            "Claude at 90% of the weekly window; Codex at 85% of the 5-hour window"
        );
    }

    #[test]
    fn auto_on_another_harness_takes_whichever_has_headroom() {
        let rows = [
            reading("codex", 300, 90.0),
            reading("claude-code", 300, 10.0),
        ];
        let out = run("auto", "opencode", &rows);
        assert_eq!(out.reviewer, Some(Reviewer::Claude));
        let out = run("auto", "opencode", &[]);
        assert_eq!(out.reviewer, Some(Reviewer::Codex));
        assert_eq!(out.reason, "no usage reading");
    }

    #[test]
    fn the_sessions_own_account_is_the_one_read() {
        let mut busy = reading("claude-code", 300, 90.0);
        busy.key.account_ref = "work".into();
        busy.observed_at = NOW - Duration::minutes(5);
        let newer = reading("claude-code", 300, 10.0);
        let rows = [busy.clone(), newer];
        let out = decide(&GateInput {
            enabled: true,
            choice: "claude",
            limit_percent: 80,
            harness: "claude-code",
            own_account: Some(&busy.key),
            host_rows: &rows,
            now: NOW,
            local_offset: UtcOffset::UTC,
        });
        assert!(!out.allowed);
        // Without the session's account, the newest reading's account counts.
        assert!(run("claude", "claude-code", &rows).allowed);
    }
}
