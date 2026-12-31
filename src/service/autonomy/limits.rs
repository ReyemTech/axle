//! The subscription gate: whether a session's harness account may take an autonomous turn,
//! from its latest limit readings (`account_limits`). Pure; the service reads the rows.
//!
//! Fail-safe: only a usable reading under the limit lets a subscription session be woken.
//! Stale, past-reset, missing and ambiguous readings all hold.

use time::{Duration, OffsetDateTime, UtcOffset};

use super::rules::Hold;
use crate::domain::Billing;
pub use crate::shared::limits::{UsageWarningSnapshot, UsageWarningWindow, WindowKind};
use crate::store::AccountLimit;

/// How long a window reading stays usable after the harness observed it.
pub const LIMIT_FRESH: Duration = Duration::minutes(15);
/// How long readings are kept before the daily sweep deletes them.
pub const LIMIT_KEEP: Duration = Duration::days(8);
/// The five-hour window, in minutes.
pub const FIVE_HOUR_MINUTES: i64 = 300;
/// The weekly window, in minutes.
pub const WEEKLY_MINUTES: i64 = 10080;

pub fn classify(minutes: i64) -> WindowKind {
    match minutes {
        FIVE_HOUR_MINUTES => WindowKind::FiveHour,
        WEEKLY_MINUTES => WindowKind::Weekly,
        m => WindowKind::Other(m),
    }
}

/// Whether a recorded hard stop still applies to `model`. General windows apply to every
/// model; a model-weekly stop applies only to its named family. Unknown model names do not
/// accidentally inherit another model's weekly stop.
pub fn stop_applies_to_model(
    stop: &crate::shared::account_limits::LimitStop,
    model: Option<&str>,
) -> bool {
    use crate::shared::account_limits::{LimitKind, ModelFamily};
    if stop.kind != LimitKind::ModelWeekly {
        return true;
    }
    let Some(stopped_family) = stop.model else {
        return false;
    };
    let Some(model) = model.map(str::to_ascii_lowercase) else {
        return false;
    };
    let selected_family = if model.contains("opus") {
        Some(ModelFamily::Opus)
    } else if model.contains("sonnet") {
        Some(ModelFamily::Sonnet)
    } else if model.contains("haiku") {
        Some(ModelFamily::Haiku)
    } else {
        None
    };
    selected_family == Some(stopped_family)
}

/// Whether `l` can be trusted at `now`: observed at most [`LIMIT_FRESH`] ago and, when the
/// harness gave a reset time, before it (the window has rolled after it, and the old number
/// says nothing about the new one).
pub fn usable(l: &AccountLimit, now: OffsetDateTime) -> bool {
    let observed = l.observed_at.min(now);
    now - observed <= LIMIT_FRESH && l.window.resets_at.is_none_or(|r| now < r)
}

/// The share still free in the fullest gated window of an account's newest usable reading,
/// in percent: how much subscription headroom it has. `None` without such a reading.
pub fn headroom(limits: &[AccountLimit], now: OffsetDateTime) -> Option<f64> {
    newest(limits)
        .into_iter()
        .filter(|l| classify(l.window.minutes).gated() && usable(l, now))
        .map(|l| 100.0 - l.window.used_percent)
        .reduce(f64::min)
}

/// Build the caller-safe snapshot from one account's rows; reject ambiguous accounts.
pub fn usage_warning_snapshot(
    limits: &[AccountLimit],
    threshold: u32,
    now: OffsetDateTime,
    local_offset_at: impl Fn(OffsetDateTime) -> UtcOffset,
) -> Option<UsageWarningSnapshot> {
    let first = limits.first()?;
    if limits.iter().any(|l| l.key != first.key) {
        return None;
    }
    let mut rows: Vec<_> = newest(limits)
        .into_iter()
        .filter(|l| classify(l.window.minutes).gated() && usable(l, now))
        .collect();
    if rows.is_empty() {
        return None;
    }
    rows.sort_by_key(|l| l.window.minutes);
    let windows = rows
        .into_iter()
        .map(|l| UsageWarningWindow {
            kind: classify(l.window.minutes),
            used_percent: l.window.used_percent.floor().max(0.0) as u32,
            observed_at: l.observed_at,
            resets_at: l.window.resets_at,
            reset_local_time: l
                .window
                .resets_at
                .map(|r| local_time(r, local_offset_at(r))),
            above_threshold: l.window.used_percent >= f64::from(threshold),
            crossing_id: crossing_id(
                &l.key.host,
                &l.key.harness,
                &l.key.account_ref,
                l.window.minutes,
                l.window.resets_at,
                threshold,
            ),
        })
        .collect();
    Some(UsageWarningSnapshot {
        label: format!("{} ({})", harness_name(&first.key.harness), first.key.host),
        threshold_percent: threshold,
        windows,
    })
}

fn crossing_id(
    host: &str,
    harness: &str,
    account_ref: &str,
    minutes: i64,
    resets_at: Option<OffsetDateTime>,
    threshold: u32,
) -> String {
    use sha2::Digest;
    let mut hash = sha2::Sha256::new();
    for part in [host.as_bytes(), harness.as_bytes(), account_ref.as_bytes()] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    hash.update(minutes.to_be_bytes());
    match resets_at {
        Some(reset) => {
            hash.update([1]);
            hash.update(reset.unix_timestamp_nanos().to_be_bytes());
        }
        None => hash.update([0]),
    }
    hash.update(threshold.to_be_bytes());
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Whether an autonomous turn may start on the account.
#[derive(Debug, Clone, PartialEq)]
pub enum GateVerdict {
    Ok,
    Hold(Hold),
}

impl GateVerdict {
    pub fn holds(&self) -> bool {
        matches!(self, GateVerdict::Hold(_))
    }
}

/// The harness as people name it.
pub fn harness_name(harness: &str) -> String {
    match harness {
        "claude-code" | "claude-sdk" => "Claude".into(),
        "codex" => "Codex".into(),
        "opencode" => "OpenCode".into(),
        other => other.into(),
    }
}

/// "Claude (mbp)", "Claude (mbp, work)" or "Codex (mbp, work, prolite)" for one account's
/// rows (all of one account): host, machine account name, plan.
pub fn account_label(limits: &[AccountLimit]) -> Option<String> {
    let first = limits.first()?;
    let newest = newest(limits);
    let parts: Vec<&str> = std::iter::once(first.key.host.as_str())
        .chain(newest.iter().find_map(|l| l.account_name.as_deref()))
        .chain(newest.iter().find_map(|l| l.plan.as_deref()))
        .collect();
    Some(format!(
        "{} ({})",
        harness_name(&first.key.harness),
        parts.join(", ")
    ))
}

/// The rows of the account's newest snapshot: windows a later snapshot no longer names
/// (Claude drops a window once it resets) are not read.
pub fn newest(limits: &[AccountLimit]) -> Vec<&AccountLimit> {
    let Some(at) = limits.iter().map(|l| l.observed_at).max() else {
        return Vec::new();
    };
    limits.iter().filter(|l| l.observed_at == at).collect()
}

/// The subscription gate on one account's rows, with `limit_percent` of the target's
/// project: no reading, or any gated window not usable, holds ("no limit reading"); any
/// usable gated window at or above the limit holds until the latest reset among those;
/// otherwise the session may be woken. `local_offset` renders the reset times.
pub fn subscription_gate(
    limits: &[AccountLimit],
    limit_percent: u32,
    now: OffsetDateTime,
    local_offset: UtcOffset,
) -> GateVerdict {
    let Some(label) = account_label(limits) else {
        return GateVerdict::Hold(Hold::NoReading {
            label: "Account".into(),
            age: None,
        });
    };
    let snapshot = newest(limits);
    let gated: Vec<_> = snapshot
        .iter()
        .filter(|l| classify(l.window.minutes).gated())
        .collect();
    if gated.is_empty() || gated.iter().any(|l| !usable(l, now)) {
        let age = snapshot.iter().map(|l| now - l.observed_at.min(now)).min();
        return GateVerdict::Hold(Hold::NoReading { label, age });
    }
    let limit = f64::from(limit_percent);
    let holding: Vec<_> = gated
        .iter()
        .filter(|l| l.window.used_percent >= limit)
        .collect();
    if holding.is_empty() {
        return GateVerdict::Ok;
    }
    let until = holding.iter().filter_map(|l| l.window.resets_at).max();
    GateVerdict::Hold(Hold::Limit {
        line: account_line(limits, limit_percent, true, local_offset),
        label,
        until,
    })
}

/// One line per account: "Claude (mbp) 5h: 62% · week: 81% (resets Tue 09:00) — holding".
/// Windows of the newest snapshot, five-hour and weekly first; a window at or above the
/// limit names its reset in `local_offset`. Percentages are rounded down, so a window shown
/// at 80% with an 80% limit is the one holding.
pub fn account_line(
    limits: &[AccountLimit],
    limit_percent: u32,
    holding: bool,
    local_offset: UtcOffset,
) -> String {
    let label = account_label(limits).unwrap_or_else(|| "Account".into());
    let mut snapshot = newest(limits);
    let rank = |l: &&AccountLimit| match classify(l.window.minutes) {
        WindowKind::FiveHour => (0, 0),
        WindowKind::Weekly => (1, 0),
        WindowKind::Other(m) => (2, m),
    };
    snapshot.sort_by_key(rank);
    let windows: Vec<String> = snapshot
        .iter()
        .map(|l| {
            let kind = classify(l.window.minutes);
            let pct = l.window.used_percent.floor() as i64;
            let reset = l
                .window
                .resets_at
                .filter(|_| kind.gated() && l.window.used_percent >= f64::from(limit_percent))
                .map(|r| format!(" (resets {})", local_time(r, local_offset)))
                .unwrap_or_default();
            format!("{}: {pct}%{reset}", kind.label())
        })
        .collect();
    format!(
        "{label} {} — {}",
        windows.join(" · "),
        if holding { "holding" } else { "ok" }
    )
}

/// The chip form of an account's gated windows: "Claude 5h 62% · week 81%" (harness, then
/// the five-hour and weekly windows of the newest snapshot, rounded down). With `at_least`,
/// only the windows at or above it ("Claude week 81%"); `None` when no window is left.
pub fn short_line(limits: &[AccountLimit], at_least: Option<u32>) -> Option<String> {
    let first = limits.first()?;
    let mut snapshot: Vec<_> = newest(limits)
        .into_iter()
        .filter(|l| classify(l.window.minutes).gated())
        .filter(|l| at_least.is_none_or(|p| l.window.used_percent >= f64::from(p)))
        .collect();
    snapshot.sort_by_key(|l| l.window.minutes);
    if snapshot.is_empty() {
        return None;
    }
    let windows: Vec<String> = snapshot
        .iter()
        .map(|l| {
            format!(
                "{} {}%",
                classify(l.window.minutes).label(),
                l.window.used_percent.floor() as i64
            )
        })
        .collect();
    let name = match snapshot.iter().find_map(|l| l.account_name.as_deref()) {
        Some(account) => format!("{} ({account})", harness_name(&first.key.harness)),
        None => harness_name(&first.key.harness),
    };
    Some(format!("{name} {}", windows.join(" · ")))
}

/// "Tue 09:00" in `offset`.
fn local_time(t: OffsetDateTime, offset: UtcOffset) -> String {
    let t = t.to_offset(offset);
    let day = match t.weekday() {
        time::Weekday::Monday => "Mon",
        time::Weekday::Tuesday => "Tue",
        time::Weekday::Wednesday => "Wed",
        time::Weekday::Thursday => "Thu",
        time::Weekday::Friday => "Fri",
        time::Weekday::Saturday => "Sat",
        time::Weekday::Sunday => "Sun",
    };
    format!("{day} {:02}:{:02}", t.hour(), t.minute())
}

/// Which gate applies to a session, by its billing (the spec's table):
///
/// | billing | gate | no data |
/// |---|---|---|
/// | subscription | its account's subscription gate | hold: no limit reading |
/// | api | the API holds (`api_holds`: budgets, unpriced usage) | — |
/// | unknown | the subscription gate when its account has a usable reading | not a target |
///
/// `who` names the session (`project/host/harness`) and `fallback_label` its harness and
/// host, for the holds that have no account to name.
#[allow(clippy::too_many_arguments)]
pub fn spend_gate(
    billing: Billing,
    who: &str,
    fallback_label: &str,
    account: Option<&[AccountLimit]>,
    api_holds: &[Hold],
    limit_percent: u32,
    now: OffsetDateTime,
    local_offset: UtcOffset,
) -> GateVerdict {
    match billing {
        Billing::Api => match api_holds.first() {
            Some(h) => GateVerdict::Hold(h.clone()),
            None => GateVerdict::Ok,
        },
        Billing::Subscription => match account {
            Some(rows) if !rows.is_empty() => {
                subscription_gate(rows, limit_percent, now, local_offset)
            }
            _ => GateVerdict::Hold(Hold::NoReading {
                label: fallback_label.into(),
                age: None,
            }),
        },
        Billing::Unknown => match account {
            Some(rows) if newest(rows).iter().any(|l| usable(l, now)) => {
                subscription_gate(rows, limit_percent, now, local_offset)
            }
            _ => GateVerdict::Hold(Hold::UnknownBilling { agent: who.into() }),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::SessionId;
    use crate::store::{AccountKey, LimitSource, LimitWindow};
    use time::macros::{datetime, offset};

    /// Tuesday 2026-12-01, 12:00 UTC.
    const NOW: OffsetDateTime = datetime!(2026-12-01 12:00 UTC);

    fn row(minutes: i64, used: f64, age_min: i64, resets_in_h: Option<i64>) -> AccountLimit {
        AccountLimit {
            account_name: None,
            key: AccountKey {
                host: "mbp".into(),
                harness: "claude-code".into(),
                account_ref: "default".into(),
            },
            window: LimitWindow {
                minutes,
                used_percent: used,
                resets_at: resets_in_h.map(|h| NOW + Duration::hours(h)),
            },
            plan: None,
            source: LimitSource::ClaudeStatusline,
            session: Some(SessionId::new()),
            observed_at: NOW - Duration::minutes(age_min),
            received_at: NOW - Duration::minutes(age_min),
        }
    }

    fn gate(rows: &[AccountLimit]) -> GateVerdict {
        subscription_gate(rows, 80, NOW, UtcOffset::UTC)
    }

    #[test]
    fn classify_by_length() {
        assert_eq!(classify(300), WindowKind::FiveHour);
        assert_eq!(classify(10080), WindowKind::Weekly);
        assert_eq!(classify(1440), WindowKind::Other(1440));
        assert!(!classify(1440).gated());
        assert_eq!(classify(1440).label(), "1d");
        assert_eq!(classify(120).label(), "2h");
        assert_eq!(classify(45).label(), "45m");
        // Codex's `primary` of 10080 minutes is the weekly window, whatever its position.
        let primary = row(10080, 34.0, 0, Some(24));
        assert_eq!(classify(primary.window.minutes), WindowKind::Weekly);
    }

    #[test]
    fn model_weekly_stop_only_holds_its_model_family() {
        use crate::shared::account_limits::{LimitKind, LimitStop, ModelFamily};
        let stop = LimitStop {
            kind: LimitKind::ModelWeekly,
            model: Some(ModelFamily::Opus),
            resets_at: Some(NOW + Duration::hours(1)),
        };
        assert!(stop_applies_to_model(&stop, Some("claude-opus-4-1")));
        assert!(!stop_applies_to_model(&stop, Some("claude-sonnet-4-5")));
        assert!(!stop_applies_to_model(&stop, Some("unknown-model")));
        let account_stop = LimitStop {
            kind: LimitKind::Weekly,
            model: None,
            resets_at: None,
        };
        assert!(stop_applies_to_model(
            &account_stop,
            Some("claude-sonnet-4-5")
        ));
    }

    #[test]
    fn usable_boundaries() {
        assert!(usable(&row(300, 1.0, 0, Some(1)), NOW));
        let fresh = AccountLimit {
            account_name: None,
            observed_at: NOW - Duration::minutes(14) - Duration::seconds(59),
            ..row(300, 1.0, 0, Some(1))
        };
        assert!(usable(&fresh, NOW));
        assert!(usable(&row(300, 1.0, 15, Some(1)), NOW));
        let stale = AccountLimit {
            account_name: None,
            observed_at: NOW - Duration::minutes(15) - Duration::seconds(1),
            ..row(300, 1.0, 0, Some(1))
        };
        assert!(!usable(&stale, NOW));
        // At the reset it is not usable any more.
        let at_reset = AccountLimit {
            account_name: None,
            window: LimitWindow {
                resets_at: Some(NOW),
                ..row(300, 1.0, 0, None).window
            },
            ..row(300, 1.0, 0, None)
        };
        assert!(!usable(&at_reset, NOW));
        // No reset time: freshness only.
        assert!(usable(&row(300, 1.0, 10, None), NOW));
        assert!(!usable(&row(300, 1.0, 16, None), NOW));
        // A reading from the future counts as now, never as fresher.
        assert!(usable(&row(300, 1.0, -60, None), NOW));
    }

    #[test]
    fn warning_snapshot_includes_low_windows_for_rearming_and_opaque_ids() {
        let mut five = row(300, 80.9, 1, Some(2));
        five.key.account_ref = "private-ref".into();
        let mut week = row(10080, 62.0, 1, Some(72));
        week.key.account_ref = "private-ref".into();
        let snapshot = usage_warning_snapshot(&[week, five], 80, NOW, |_| UtcOffset::UTC).unwrap();
        assert_eq!(snapshot.label, "Claude (mbp)");
        assert_eq!(snapshot.windows.len(), 2);
        assert_eq!(snapshot.windows[0].kind, WindowKind::FiveHour);
        assert_eq!(snapshot.windows[0].used_percent, 80);
        assert!(snapshot.windows[0].above_threshold);
        assert!(!snapshot.windows[1].above_threshold);
        assert_ne!(
            snapshot.windows[0].crossing_id,
            snapshot.windows[1].crossing_id
        );
        assert!(!format!("{snapshot:?}").contains("private-ref"));
    }

    #[test]
    fn warning_reset_time_uses_the_offset_at_reset_not_observation() {
        let snapshot = usage_warning_snapshot(&[row(300, 85.0, 1, Some(2))], 80, NOW, |at| {
            if at > NOW {
                time::macros::offset!(+02:00)
            } else {
                UtcOffset::UTC
            }
        })
        .unwrap();
        assert_eq!(
            snapshot.windows[0].reset_local_time.as_deref(),
            Some("Tue 16:00")
        );
    }

    #[test]
    fn warning_crossing_id_changes_when_reset_generation_changes() {
        let first =
            usage_warning_snapshot(&[row(300, 80.0, 1, Some(2))], 80, NOW, |_| UtcOffset::UTC)
                .unwrap();
        let next =
            usage_warning_snapshot(&[row(300, 80.0, 1, Some(3))], 80, NOW, |_| UtcOffset::UTC)
                .unwrap();
        assert_ne!(first.windows[0].crossing_id, next.windows[0].crossing_id);
    }

    #[test]
    fn warning_snapshot_ignores_stale_expired_and_ambiguous_rows() {
        assert!(
            usage_warning_snapshot(&[row(300, 90.0, 16, Some(2))], 80, NOW, |_| UtcOffset::UTC)
                .is_none()
        );
        assert!(
            usage_warning_snapshot(&[row(300, 90.0, 1, Some(0))], 80, NOW, |_| UtcOffset::UTC)
                .is_none()
        );
        let mut other = row(10080, 90.0, 1, Some(12));
        other.key.account_ref = "other".into();
        assert!(
            usage_warning_snapshot(&[row(300, 90.0, 1, Some(2)), other], 80, NOW, |_| {
                UtcOffset::UTC
            })
            .is_none()
        );
    }

    #[test]
    fn chips_and_holds_name_the_machine_account() {
        let named = |minutes, used| AccountLimit {
            account_name: Some("work".into()),
            ..row(minutes, used, 1, Some(2))
        };
        let rows = [named(300, 62.0), named(10080, 81.0)];
        assert_eq!(account_label(&rows).as_deref(), Some("Claude (mbp, work)"));
        assert_eq!(
            short_line(&rows, None).as_deref(),
            Some("Claude (work) 5h 62% · week 81%")
        );
        let GateVerdict::Hold(Hold::Limit { label, line, .. }) = gate(&rows) else {
            panic!("holds at 81%");
        };
        assert_eq!(label, "Claude (mbp, work)");
        assert!(line.starts_with("Claude (mbp, work) "), "{line}");
        // The normal login stays as it was.
        assert_eq!(
            short_line(&[row(300, 62.0, 1, Some(2))], None).as_deref(),
            Some("Claude 5h 62%")
        );
    }

    #[test]
    fn gate_holds_at_limit() {
        assert_eq!(gate(&[row(300, 79.9, 1, Some(2))]), GateVerdict::Ok);
        let held = gate(&[row(300, 80.0, 1, Some(2))]);
        let GateVerdict::Hold(Hold::Limit { until, line, label }) = held else {
            panic!("{held:?}");
        };
        assert_eq!(until, Some(NOW + Duration::hours(2)));
        assert_eq!(label, "Claude (mbp)");
        assert_eq!(line, "Claude (mbp) 5h: 80% (resets Tue 14:00) — holding");
        // The limit is per project: at 90% the same account runs.
        assert_eq!(
            subscription_gate(&[row(300, 80.0, 1, Some(2))], 90, NOW, UtcOffset::UTC),
            GateVerdict::Ok
        );
    }

    #[test]
    fn gate_resumes_after_the_window_resets() {
        // At 85% of the 5-hour window, resetting in 2 hours: held until then.
        let full = [row(300, 85.0, 1, Some(2)), row(10080, 40.0, 1, Some(72))];
        assert!(matches!(gate(&full), GateVerdict::Hold(Hold::Limit { .. })));
        // Past the reset the old number says nothing: held for a fresh reading, not stopped.
        let after = NOW + Duration::hours(2) + Duration::minutes(1);
        assert!(matches!(
            subscription_gate(&full, 80, after, UtcOffset::UTC),
            GateVerdict::Hold(Hold::NoReading { .. })
        ));
        // The harness's next reading of the new window lets autonomy go again by itself.
        let fresh: Vec<AccountLimit> = [(300, 3.0, 5), (10080, 41.0, 72)]
            .into_iter()
            .map(|(minutes, used, resets_h)| {
                let mut r = row(minutes, used, 0, Some(resets_h));
                r.observed_at = after;
                r.received_at = after;
                r
            })
            .chain(full.iter().cloned())
            .collect();
        assert_eq!(
            subscription_gate(&fresh, 80, after, UtcOffset::UTC),
            GateVerdict::Ok
        );
    }

    #[test]
    fn gate_holds_on_any_window() {
        let rows = [row(300, 30.0, 1, Some(2)), row(10080, 81.0, 1, Some(72))];
        let GateVerdict::Hold(Hold::Limit { until, line, .. }) = gate(&rows) else {
            panic!();
        };
        assert_eq!(until, Some(NOW + Duration::hours(72)));
        assert_eq!(
            line,
            "Claude (mbp) 5h: 30% · week: 81% (resets Fri 12:00) — holding"
        );
        // Both holding: until the later reset.
        let both = [row(300, 95.0, 1, Some(2)), row(10080, 81.0, 1, Some(72))];
        let GateVerdict::Hold(Hold::Limit { until, .. }) = gate(&both) else {
            panic!();
        };
        assert_eq!(until, Some(NOW + Duration::hours(72)));
    }

    #[test]
    fn gate_holds_without_reading() {
        // None at all.
        assert!(matches!(
            gate(&[]),
            GateVerdict::Hold(Hold::NoReading { age: None, .. })
        ));
        // Stale.
        assert_eq!(
            gate(&[row(300, 10.0, 40, Some(2))]),
            GateVerdict::Hold(Hold::NoReading {
                label: "Claude (mbp)".into(),
                age: Some(Duration::minutes(40)),
            })
        );
        // Past its reset, however fresh, and however low it read.
        assert!(matches!(
            gate(&[row(300, 10.0, 1, Some(-1))]),
            GateVerdict::Hold(Hold::NoReading { .. })
        ));
        // One gated window usable, the other not: hold.
        assert!(matches!(
            gate(&[row(300, 10.0, 1, Some(2)), row(10080, 10.0, 1, Some(-1))]),
            GateVerdict::Hold(Hold::NoReading { .. })
        ));
        // A window an older snapshot named and the newest does not is not read.
        assert_eq!(
            gate(&[row(300, 99.0, 30, Some(-1)), row(10080, 10.0, 1, Some(72))]),
            GateVerdict::Ok
        );
    }

    #[test]
    fn other_window_not_gated() {
        assert_eq!(
            gate(&[row(300, 10.0, 1, Some(2)), row(1440, 99.0, 1, Some(5))]),
            GateVerdict::Ok
        );
        // A snapshot with no five-hour or weekly window at all cannot clear the gate.
        assert!(matches!(
            gate(&[row(1440, 1.0, 1, Some(5))]),
            GateVerdict::Hold(Hold::NoReading { .. })
        ));
    }

    #[test]
    fn spend_gate_table() {
        let ok = [row(300, 10.0, 1, Some(2))];
        let full = [row(300, 90.0, 1, Some(2))];
        let stale = [row(300, 10.0, 60, Some(2))];
        let budget = [Hold::ApiBudget {
            spent: 21e6,
            limit: 20e6,
        }];
        let g = |billing, account: Option<&[AccountLimit]>, api: &[Hold]| {
            spend_gate(
                billing,
                "p/mbp/claude-code",
                "Claude (mbp)",
                account,
                api,
                80,
                NOW,
                UtcOffset::UTC,
            )
        };
        // Subscription: the account's gate; no account is no reading.
        assert_eq!(g(Billing::Subscription, Some(&ok), &[]), GateVerdict::Ok);
        assert!(matches!(
            g(Billing::Subscription, Some(&full), &[]),
            GateVerdict::Hold(Hold::Limit { .. })
        ));
        assert_eq!(
            g(Billing::Subscription, None, &budget),
            GateVerdict::Hold(Hold::NoReading {
                label: "Claude (mbp)".into(),
                age: None
            })
        );
        // API: only the API holds, whatever the account reads.
        assert_eq!(g(Billing::Api, Some(&full), &[]), GateVerdict::Ok);
        assert_eq!(
            g(Billing::Api, None, &budget),
            GateVerdict::Hold(budget[0].clone())
        );
        // Unknown: the account's gate when it has a usable reading, else not a target.
        assert_eq!(g(Billing::Unknown, Some(&ok), &[]), GateVerdict::Ok);
        assert!(matches!(
            g(Billing::Unknown, Some(&full), &[]),
            GateVerdict::Hold(Hold::Limit { .. })
        ));
        for account in [None, Some(&stale[..])] {
            assert_eq!(
                g(Billing::Unknown, account, &[]),
                GateVerdict::Hold(Hold::UnknownBilling {
                    agent: "p/mbp/claude-code".into()
                })
            );
        }
    }

    #[test]
    fn account_line_text() {
        let mut codex = row(10080, 34.4, 1, Some(72));
        codex.key.harness = "codex".into();
        codex.plan = Some("prolite".into());
        assert_eq!(
            account_line(&[codex], 80, false, UtcOffset::UTC),
            "Codex (mbp, prolite) week: 34% — ok"
        );
        // The reset in the server's local time: 2026-12-04 12:00 UTC is Fri 07:00 at UTC−5.
        let rows = [row(10080, 81.0, 1, Some(72)), row(300, 62.0, 1, Some(2))];
        assert_eq!(
            account_line(&rows, 80, true, offset!(-5)),
            "Claude (mbp) 5h: 62% · week: 81% (resets Fri 07:00) — holding"
        );
        // Rounded down: 79.9 reads 79%.
        assert_eq!(
            account_line(&[row(300, 79.9, 1, Some(2))], 80, false, UtcOffset::UTC),
            "Claude (mbp) 5h: 79% — ok"
        );
    }
}
