//! Subscription capacity: who may take work by the headroom of their harness account, and
//! who goes first. Pure; callers read the `account_limits` rows.
//!
//! One implementation for every router: autonomy pick up and chain, the new-task fan-out,
//! and the plain router (`WakeService::route_with` without an allow-list). Fleets 5/7
//! (FleetPolicy) reuses it to pick a run's credential:
//!
//! 1. [`headroom_of`] reads one account's rows into a [`Headroom`] (or `None`).
//! 2. [`gate`] drops the candidates held at the limit. It fails open: only a usable reading
//!    at or above the limit drops one, and a human trigger drops nobody.
//! 3. [`rank`] puts the most headroom first and candidates without a reading last.

use time::OffsetDateTime;

use crate::domain::WakeTrigger;
use crate::service::autonomy::limits::{self, classify};
use crate::store::AccountLimit;

/// One account's usable reading: the used share of its fullest gated window (five-hour or
/// weekly), in percent.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Headroom {
    pub used: f64,
}

impl Headroom {
    /// The share still free, in percent.
    pub fn free(self) -> f64 {
        100.0 - self.used
    }
}

/// Something that may take work (a session, a credential), with its account's headroom.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate<T> {
    pub item: T,
    pub headroom: Option<Headroom>,
}

/// The headroom of one account's rows (as [`limits::headroom`]), when its newest snapshot is a
/// usable reading: it names a gated window and every gated window in it is usable (the
/// subscription gate's own definition). `None` otherwise: no reading, stale, past reset.
pub fn headroom_of(limits: &[AccountLimit], now: OffsetDateTime) -> Option<Headroom> {
    let snapshot = limits::newest(limits);
    if snapshot
        .iter()
        .any(|l| classify(l.window.minutes).gated() && !limits::usable(l, now))
    {
        return None;
    }
    // `used` straight from the rows (not `100 - limits::headroom`), so the gate compares
    // the same number the subscription gate does.
    snapshot
        .iter()
        .filter(|l| classify(l.window.minutes).gated())
        .map(|l| l.window.used_percent)
        .reduce(f64::max)
        .map(|used| Headroom { used })
}

/// Headroom of the account a fleet node's next run of `harness` launches with, from the
/// node's readings. An offer that names its account (`account_ref`) is judged on that
/// account's rows alone, so a newer reading of another account never decides it. A legacy
/// offer without one is judged on the harness's rows only while at most one account has a
/// usable reading: several are ambiguous and fail open.
pub fn offer_headroom(
    rows: &[AccountLimit],
    harness: &str,
    account_ref: Option<&str>,
    now: OffsetDateTime,
) -> Option<Headroom> {
    let rows: Vec<AccountLimit> = rows
        .iter()
        .filter(|l| l.key.harness == harness && account_ref.is_none_or(|r| l.key.account_ref == r))
        .cloned()
        .collect();
    if account_ref.is_none() {
        let fresh: std::collections::HashSet<&str> = rows
            .iter()
            .filter(|l| limits::usable(l, now))
            .map(|l| l.key.account_ref.as_str())
            .collect();
        if fresh.len() > 1 {
            return None;
        }
    }
    headroom_of(&rows, now)
}

/// Whether `headroom` holds its account at `limit_percent`: a usable reading at or above it.
/// No reading never holds.
pub fn over_limit(headroom: Option<Headroom>, limit_percent: u32) -> bool {
    headroom.is_some_and(|h| h.used >= f64::from(limit_percent))
}

/// `candidates` without those [`over_limit`] at `limit_percent`, in order. A human trigger
/// (see [`crate::service::wake::human_trigger`]) keeps every candidate: the human asked.
pub fn gate<T>(
    candidates: Vec<Candidate<T>>,
    limit_percent: u32,
    trigger: WakeTrigger,
) -> Vec<Candidate<T>> {
    if crate::service::wake::human_trigger(trigger) {
        return candidates;
    }
    candidates
        .into_iter()
        .filter(|c| !over_limit(c.headroom, limit_percent))
        .collect()
}

/// Sorts `candidates` by the most headroom first; those without a reading go last. Stable:
/// equal candidates keep the caller's order.
pub fn rank<T>(candidates: &mut [Candidate<T>]) {
    candidates.sort_by(|a, b| {
        let used = |c: &Candidate<T>| c.headroom.map_or(f64::INFINITY, |h| h.used);
        used(a).total_cmp(&used(b))
    });
}

/// Why headroom picked a candidate, for a `routed` note ("Picked: …"): "only session under
/// the limit" when the gate dropped every other one, "most headroom (Claude 34% used)" when
/// it has a reading and no other candidate has more headroom. `picked` is its headroom,
/// `harness` its harness, `kept` the headroom of every candidate [`gate`] kept and `dropped`
/// how many it dropped. `None` when headroom did not decide the pick: a lone candidate, or
/// one picked past a candidate with more headroom (held by a wake cap, say).
pub fn pick_reason(
    picked: Option<Headroom>,
    harness: &str,
    kept: &[Option<Headroom>],
    dropped: usize,
) -> Option<String> {
    if kept.len() == 1 && dropped > 0 {
        return Some("only session under the limit".into());
    }
    let h = picked?;
    let most = kept.len() > 1 && kept.iter().flatten().all(|o| h.used <= o.used);
    most.then(|| {
        format!(
            "most headroom ({} {:.0}% used)",
            limits::harness_name(harness),
            h.used
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(item: u32, used: Option<f64>) -> Candidate<u32> {
        Candidate {
            item,
            headroom: used.map(|used| Headroom { used }),
        }
    }

    fn items(cs: &[Candidate<u32>]) -> Vec<u32> {
        cs.iter().map(|c| c.item).collect()
    }

    fn account_limit(account_ref: &str, used: f64, observed_at: OffsetDateTime) -> AccountLimit {
        AccountLimit {
            key: crate::store::AccountKey {
                host: "node".into(),
                harness: "claude-code".into(),
                account_ref: account_ref.into(),
            },
            window: crate::store::LimitWindow {
                minutes: 300,
                used_percent: used,
                resets_at: Some(OffsetDateTime::UNIX_EPOCH + time::Duration::days(30)),
            },
            account_name: None,
            plan: None,
            source: crate::store::LimitSource::ClaudeStatusline,
            session: None,
            observed_at,
            received_at: observed_at,
        }
    }

    #[test]
    fn offer_headroom_selects_one_account_and_fails_open_when_ambiguous() {
        let now = OffsetDateTime::UNIX_EPOCH + time::Duration::days(1);
        let h =
            |rows: &[AccountLimit], r: Option<&str>| offer_headroom(rows, "claude-code", r, now);
        let rows = [
            account_limit("selected", 100.0, now - time::Duration::minutes(1)),
            account_limit("other", 10.0, now),
        ];
        assert_eq!(h(&rows, Some("selected")), Some(Headroom { used: 100.0 }));
        assert_eq!(h(&rows, Some("other")), Some(Headroom { used: 10.0 }));
        assert_eq!(h(&rows, None), None, "two fresh accounts are ambiguous");
        assert_eq!(h(&rows, Some("missing")), None);
        assert_eq!(h(&rows[..1], None), Some(Headroom { used: 100.0 }));
        assert_eq!(
            offer_headroom(&rows, "codex", Some("selected"), now),
            None,
            "another harness's rows never count"
        );
        let old = now - time::Duration::minutes(16);
        let stale = [account_limit("selected", 100.0, old)];
        assert_eq!(h(&stale, Some("selected")), None);
        // A legacy offer is not made ambiguous by an account that no longer reports.
        let legacy = [
            account_limit("old", 10.0, old),
            account_limit("now", 100.0, now),
        ];
        assert_eq!(h(&legacy, None), Some(Headroom { used: 100.0 }));
    }

    #[test]
    fn gate_drops_only_a_reading_at_or_above_the_limit() {
        let cs = vec![
            c(1, Some(80.0)),
            c(2, Some(79.9)),
            c(3, None),
            c(4, Some(95.0)),
        ];
        let kept = gate(cs, 80, WakeTrigger::Queue);
        assert_eq!(items(&kept), vec![2, 3]);
    }

    #[test]
    fn a_human_trigger_drops_nobody() {
        let cs = vec![c(1, Some(99.0)), c(2, None)];
        let kept = gate(cs, 80, WakeTrigger::StartNow);
        assert_eq!(items(&kept), vec![1, 2]);
    }

    #[test]
    fn rank_puts_most_headroom_first_and_no_reading_last() {
        let mut cs = vec![
            c(1, None),
            c(2, Some(60.0)),
            c(3, Some(10.0)),
            c(4, None),
            c(5, Some(60.0)),
        ];
        rank(&mut cs);
        assert_eq!(items(&cs), vec![3, 2, 5, 1, 4]);
    }

    #[test]
    fn pick_reason_names_what_headroom_decided() {
        let h = |used| Some(Headroom { used });
        assert_eq!(
            pick_reason(h(34.0), "claude-code", &[h(34.0), h(60.0), None], 0).as_deref(),
            Some("most headroom (Claude 34% used)")
        );
        assert_eq!(
            pick_reason(h(50.0), "codex", &[h(50.0)], 2).as_deref(),
            Some("only session under the limit")
        );
        // A lone candidate, one past more headroom, and one without a reading: not headroom.
        assert_eq!(pick_reason(h(10.0), "codex", &[h(10.0)], 0), None);
        assert_eq!(pick_reason(h(60.0), "codex", &[h(34.0), h(60.0)], 0), None);
        assert_eq!(pick_reason(None, "codex", &[h(34.0), None], 0), None);
    }

    #[test]
    fn headroom_of_needs_every_gated_window_usable() {
        use crate::store::{AccountKey, LimitSource, LimitWindow};
        let now = OffsetDateTime::UNIX_EPOCH + time::Duration::days(1000);
        let row = |minutes, used, resets_at| AccountLimit {
            account_name: None,
            key: AccountKey {
                host: "mbp".into(),
                harness: "claude-code".into(),
                account_ref: "a".into(),
            },
            window: LimitWindow {
                minutes,
                used_percent: used,
                resets_at,
            },
            plan: None,
            source: LimitSource::ClaudeStatusline,
            session: None,
            observed_at: now,
            received_at: now,
        };
        let both = [row(300, 40.0, None), row(10080, 70.0, None)];
        assert_eq!(headroom_of(&both, now), Some(Headroom { used: 70.0 }));
        assert_eq!(headroom_of(&both, now).unwrap().free(), 30.0);
        let past_reset = [row(300, 40.0, Some(now)), row(10080, 70.0, None)];
        assert_eq!(headroom_of(&past_reset, now), None);
        assert_eq!(headroom_of(&[], now), None);
    }
}
