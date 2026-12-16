//! What this process knows about its own delivery engine: when it started, its last reconcile
//! and each credential lane's budget use. In memory only, so each server (each replica) has
//! its own and a restart clears it; the Engine page labels these figures "this server".
//! `Engine::from_state` attaches the scope's `AppState::engine`; nothing else writes it.

use std::sync::{Arc, Mutex};

use time::OffsetDateTime;

/// One API's share of a credential's rate budget in the current window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareView {
    /// `graphql` or `rest`.
    pub api: &'static str,
    /// The share of the window's starting budget the engine may spend.
    pub percent: u8,
    /// When the window resets; `None` before the first answer.
    pub window_reset: Option<OffsetDateTime>,
    /// What GitHub reported remaining when the window started.
    pub window_start: Option<u32>,
    /// `window_start * percent / 100`.
    pub share: Option<u32>,
    pub spent: u32,
    /// The part of `spent` charged to background reads (reconcile work and a repository
    /// pass's secondary reads), which stop at `source::BACKGROUND_PERCENT` of `share`.
    pub spent_background: u32,
    /// Units held by requests in flight.
    pub reserved: u32,
}

impl ShareView {
    /// Where background reads stop (`None`: the window is not known yet).
    pub fn background_cap(&self) -> Option<u32> {
        let share = self.share?;
        Some(
            u32::try_from(super::source::BudgetClass::Background.cap(u64::from(share)))
                .unwrap_or(u32::MAX),
        )
    }

    /// What only webhook, rule and manual work may still spend: the share above the
    /// background cap that is not used yet.
    pub fn reserve_left(&self) -> Option<u32> {
        let used = self.spent.saturating_add(self.reserved);
        Some(self.share?.saturating_sub(used.max(self.background_cap()?)))
    }
}

/// One credential lane: its label (such as `env:AXL_GITHUB_TOKEN` or
/// `app:installation/7`, never token text), its shares and the backoff it is under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialBudget {
    pub credential: String,
    pub shares: Vec<ShareView>,
    /// The limit's error class and when it ends, only while it has not ended.
    pub backoff: Option<(&'static str, OffsetDateTime)>,
    /// `delivery.github_budget_percent` as it applies to this credential and where it comes
    /// from (`delivery::engine::budget`); `None` when the lane has no share (uncapped).
    pub setting: Option<super::budget::EffectivePercent>,
    /// REST requests sent with `If-None-Match` since this server started, and how many of
    /// them GitHub answered 304 (a free answer: no rate-limit cost).
    pub conditional: u64,
    pub free_answers: u64,
}

/// Where the runtime reads budgets from (the engine's GitHub transport).
pub trait BudgetSource: Send + Sync {
    fn budgets(&self) -> Vec<CredentialBudget>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconcileMark {
    pub at: OffsetDateTime,
    /// Repos the reconcile queued.
    pub repos: usize,
}

/// A copy of the runtime at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeView {
    pub started_at: OffsetDateTime,
    pub host: String,
    pub last_reconcile: Option<ReconcileMark>,
    /// When the run loop plans the next reconcile; `None` until it has planned one.
    pub next_reconcile: Option<OffsetDateTime>,
    pub budgets: Vec<CredentialBudget>,
}

struct Attached {
    started_at: OffsetDateTime,
    host: String,
    source: Arc<dyn BudgetSource>,
    last_reconcile: Option<ReconcileMark>,
    next_reconcile: Option<OffsetDateTime>,
}

/// The handle on `AppState`. Clones share one state; `Default` is detached.
#[derive(Clone, Default)]
pub struct EngineRuntime(Arc<Mutex<Option<Attached>>>);

impl std::fmt::Debug for EngineRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineRuntime")
            .field("attached", &self.lock().is_some())
            .finish()
    }
}

impl EngineRuntime {
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Attached>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A detached handle that shares nothing with this one: what a state for another scope
    /// starts from.
    pub fn detached() -> Self {
        Self::default()
    }

    /// Marks the engine as running in this process from `started_at`, reading budgets from
    /// `source`. A second attach replaces the first.
    pub fn attach(&self, started_at: OffsetDateTime, host: String, source: Arc<dyn BudgetSource>) {
        *self.lock() = Some(Attached {
            started_at,
            host,
            source,
            last_reconcile: None,
            next_reconcile: None,
        });
    }

    /// A reconcile at `at` queued `repos` repos. Nothing before `attach`.
    pub fn note_reconcile(&self, at: OffsetDateTime, repos: usize) {
        if let Some(a) = self.lock().as_mut() {
            a.last_reconcile = Some(ReconcileMark { at, repos });
        }
    }

    /// The run loop plans the next reconcile for `at`. Nothing before `attach`.
    pub fn note_next_reconcile(&self, at: OffsetDateTime) {
        if let Some(a) = self.lock().as_mut() {
            a.next_reconcile = Some(at);
        }
    }

    /// `None` before `attach`. Budgets are read from the source now, outside the lock.
    pub fn view(&self) -> Option<RuntimeView> {
        let (mut view, source) = {
            let g = self.lock();
            let a = g.as_ref()?;
            (
                RuntimeView {
                    started_at: a.started_at,
                    host: a.host.clone(),
                    last_reconcile: a.last_reconcile,
                    next_reconcile: a.next_reconcile,
                    budgets: Vec::new(),
                },
                a.source.clone(),
            )
        };
        view.budgets = source.budgets();
        Some(view)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    struct Fixed;

    impl BudgetSource for Fixed {
        fn budgets(&self) -> Vec<CredentialBudget> {
            vec![CredentialBudget {
                credential: "env:AXL_GITHUB_TOKEN".into(),
                shares: vec![],
                backoff: None,
                setting: None,
                conditional: 0,
                free_answers: 0,
            }]
        }
    }

    #[test]
    fn runtime_is_detached_until_attached_and_clones_share_it() {
        let t0 = datetime!(2026-12-09 9:00 UTC);
        let r = EngineRuntime::default();
        r.note_reconcile(t0, 3);
        assert!(r.view().is_none());
        let shared = r.clone();
        r.attach(t0, "github.com".into(), Arc::new(Fixed));
        let v = shared.view().expect("attached");
        assert_eq!(v.last_reconcile, None, "a note before attach is dropped");
        shared.note_reconcile(t0, 2);
        shared.note_next_reconcile(t0 + time::Duration::minutes(10));
        let v = r.view().unwrap();
        assert_eq!(v.last_reconcile, Some(ReconcileMark { at: t0, repos: 2 }));
        assert_eq!(v.next_reconcile, Some(t0 + time::Duration::minutes(10)));
        assert_eq!(v.budgets[0].credential, "env:AXL_GITHUB_TOKEN");
        assert!(EngineRuntime::detached().view().is_none());
    }
}
