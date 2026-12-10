//! The engine: the reconcile loop, nudges, the rule pass and the hourly prune. It reads
//! through the forge and writes its own queue, `pr_snapshots`, its observe log
//! (`engine_observations`), the decisions its rules make (`engine_actions`) and how they
//! compare with the old poller (`engine_shadow_diffs`). For a rule nobody set to `engine`
//! (the default) that is all: it never writes a task, message, note or mark, and never sends
//! a forge write. A rule set to `engine` in `delivery.engine_rules` is performed for real
//! (`execute`, `perform`), after its marks are backfilled from the old poller (`backfill`).
//! It attaches the state's `EngineRuntime` (start, last reconcile, budgets) and sends one
//! `EngineActivity` hint per busy tick.

use std::sync::Arc;
use std::time::Duration;

use super::github::{GithubForge, GithubForgeOptions};
use super::model::{ForgeKind, ForgeRepo};
use super::observe::Observer;
use super::queue::{enqueue_nudge, enqueue_reconcile};
use super::review::Codex;
use super::rules::RulePass;
use super::status::EngineRuntime;
use crate::clock::Clock;
use crate::delivery::github::poller::{LogSink, PollerHandle, stderr_log};
use crate::http::{AppState, Shutdown};
use crate::store::{ENGINE_PRUNE_BATCH, EnginePruned, Store, StoreResult};

/// The share of the remaining rate budget the shadow may spend per window.
pub const SHADOW_BUDGET_PERCENT: u8 = 20;
/// Requests in flight at once on the shadow's credential.
pub const SHADOW_CONCURRENCY: usize = 4;
/// How often the engine log is pruned.
pub const PRUNE_EVERY: Duration = Duration::from_secs(3600);
/// The shortest wait between ticks for queued work, so an item already due (one a drain
/// could not finish, or a past-due retry) cannot spin the loop.
pub const MIN_WAKE: Duration = Duration::from_secs(1);

/// The shortest wait after a rule switches to the engine before the engine acts for it.
pub const MIN_SWITCH_GRACE: Duration = Duration::from_secs(120);

/// How long the engine only records a rule after it switched to the engine: two old-poller
/// intervals (a cycle that read the old setting may still be acting), at least
/// `MIN_SWITCH_GRACE`.
pub fn switch_grace(poll: Duration) -> time::Duration {
    let grace = (poll * 2).max(MIN_SWITCH_GRACE);
    time::Duration::try_from(grace).unwrap_or(time::Duration::minutes(2))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ShadowReport {
    pub enqueued: usize,
    pub finished: usize,
    pub failed: usize,
    /// PRs the rule pass decided on.
    pub decided: usize,
}

pub struct ShadowEngine {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    observer: Observer,
    rules: RulePass,
    host: String,
    reconcile: Duration,
    /// The reconcile interval while webhooks are not healthy (`AXL_GITHUB_POLL_SECS`).
    fallback: Duration,
    retention_days: u32,
    handle: PollerHandle,
    log: LogSink,
    runtime: EngineRuntime,
    bus: crate::events::EventBus,
}

impl ShadowEngine {
    /// `None` unless `config.engine_shadow` and `state.github` are both set.
    pub fn from_state(state: &AppState) -> Option<Self> {
        if !state.config.engine_shadow {
            return None;
        }
        let github = state.github.as_ref()?;
        let forge = Arc::new(GithubForge::new(
            state.config.github.api_url.clone(),
            github.read.clone(),
            state.clock.clone(),
            GithubForgeOptions {
                concurrency: SHADOW_CONCURRENCY,
                budget_percent: Some(SHADOW_BUDGET_PERCENT),
            },
        ));
        let host = forge.host().to_string();
        state
            .engine
            .attach(state.clock.now(), host.clone(), forge.clone());
        let handle = state.poller.clone().unwrap_or_default();
        handle.listen_engine();
        let log = stderr_log();
        // The write credential is resolved only to decide as live mode would (see
        // `RulePass::write`); shadow mode never sends with it.
        let write: Arc<dyn crate::delivery::github::credentials::GithubCredentials> = Arc::new(
            crate::delivery::github::credentials::ByPurpose(github.clone()),
        );
        let rules = RulePass::new(
            state.store.clone(),
            state.clock.clone(),
            host.clone(),
            Some(write),
            Arc::new(Codex),
            log.clone(),
        )
        .with_rules(state.engine_rules.clone())
        .with_handlers(state.action_handlers.clone());
        // Live mode for the rules set to `engine`: writes with the merge-purpose credential
        // (App or token, per repo), effects through the delivery service.
        let writer = Arc::new(crate::delivery::github::client::GithubClient::new(
            state.config.github.api_url.clone(),
            Arc::new(crate::delivery::github::credentials::ByPurpose(
                github.clone(),
            )),
            state.store.clone(),
            state.clock.clone(),
        ));
        let performer = Arc::new(super::perform::ServicePerformer::new(
            state.delivery.clone(),
            Some(writer),
            state.action_handlers.clone(),
        ));
        let cutover = state.delivery.cutover().clone();
        cutover.set_engine_running(true);
        let rules = rules.with_live(cutover, performer, switch_grace(state.config.github.poll));
        Some(Self {
            rules,
            store: state.store.clone(),
            clock: state.clock.clone(),
            observer: Observer::new(
                state.store.clone(),
                state.clock.clone(),
                forge.clone(),
                log.clone(),
            )
            .with_extensions(state.observer_extensions.clone())
            .with_projector(Arc::new(
                super::project::Projector::new(state.delivery.clone(), Arc::new(Codex))
                    .with_forge(forge),
            )),
            host,
            reconcile: state.config.engine_reconcile,
            fallback: state.config.github.poll,
            retention_days: state.config.engine_log_retention_days,
            handle,
            log,
            runtime: state.engine.clone(),
            bus: state.bus.clone(),
        })
    }

    /// How long until the next reconcile: `AXL_ENGINE_RECONCILE_SECS` while this scope's
    /// webhooks are healthy, else at most `AXL_GITHUB_POLL_SECS`
    /// (`service::forge_webhooks::reconcile_interval`). A failed health read counts as not
    /// healthy.
    pub async fn reconcile_every(&self) -> Duration {
        use crate::service::forge_webhooks::{reconcile_interval, summary};
        let healthy =
            match summary(&*self.store, ForgeKind::Github.as_str(), self.clock.now()).await {
                Ok(s) => s.healthy,
                Err(e) => {
                    (self.log)(format!("engine: read webhook health: {e}"));
                    false
                }
            };
        reconcile_interval(self.reconcile, self.fallback, healthy)
    }

    fn reconcile_gap(&self) -> time::Duration {
        time::Duration::try_from(self.reconcile).unwrap_or(time::Duration::minutes(10))
    }

    /// Enqueues a reconcile when `reconcile`, enqueues each pending nudge, drains, then runs
    /// the rule pass.
    pub async fn tick_once(&self, reconcile: bool) -> ShadowReport {
        let mut report = ShadowReport::default();
        let now = self.clock.now();
        if reconcile {
            match enqueue_reconcile(&*self.store, &self.host, now).await {
                Ok(n) => {
                    report.enqueued += n;
                    self.runtime.note_reconcile(now, n);
                }
                Err(e) => (self.log)(format!("engine: enqueue reconcile: {e}")),
            }
        }
        for repo in self.handle.take_engine_nudges() {
            let repo = ForgeRepo {
                forge: ForgeKind::Github,
                host: self.host.clone(),
                path: repo.to_string(),
            };
            match enqueue_nudge(&*self.store, &repo, now).await {
                Ok(_) => report.enqueued += 1,
                Err(e) => (self.log)(format!("engine: enqueue nudge: {e}")),
            }
        }
        let (finished, failed) = self
            .observer
            .drain(SHADOW_CONCURRENCY, self.reconcile_gap())
            .await;
        report.finished = finished;
        report.failed = failed;
        report.decided = self.rules.run().await.prs;
        if (report.enqueued, report.finished, report.failed) != (0, 0, 0) {
            let hint = crate::events::Event::EngineActivity {
                enqueued: report.enqueued,
                finished: report.finished,
                failed: report.failed,
            };
            if let Err(e) = self.bus.publish(hint).await {
                (self.log)(format!("engine: publish activity: {e}"));
            }
        }
        report
    }

    /// Prunes the engine log until a batch comes back short; nothing with retention 0.
    pub async fn prune_once(&self) -> StoreResult<EnginePruned> {
        let mut total = EnginePruned::default();
        if self.retention_days == 0 {
            return Ok(total);
        }
        let before = self.clock.now() - time::Duration::days(i64::from(self.retention_days));
        loop {
            let p = self
                .store
                .prune_engine_log(before, ENGINE_PRUNE_BATCH)
                .await?;
            total.actions += p.actions;
            total.snapshots += p.snapshots;
            total.shadow_diffs += p.shadow_diffs;
            total.observations += p.observations;
            let batch = u64::from(ENGINE_PRUNE_BATCH);
            if p.actions < batch
                && p.snapshots < batch
                && p.shadow_diffs < batch
                && p.observations < batch
            {
                return Ok(total);
            }
        }
    }

    /// How long the loop sleeps: until the next reconcile (`until_reconcile` from now) or
    /// until the earliest queued item becomes due (a retry's backoff, a lease running out),
    /// whichever is first, and never less than `MIN_WAKE`. A failed queue read waits for
    /// the reconcile.
    pub async fn next_wake_in(&self, until_reconcile: Duration) -> Duration {
        let due = match self.store.next_engine_work_due().await {
            Ok(due) => due,
            Err(e) => {
                (self.log)(format!("engine: read next due: {e}"));
                None
            }
        };
        let until_due =
            due.map(|at| Duration::try_from(at - self.clock.now()).unwrap_or(Duration::ZERO));
        until_due
            .map_or(until_reconcile, |d| d.min(until_reconcile))
            .max(MIN_WAKE)
    }

    /// A tick in its own task, so a panic is logged and the loop goes on.
    async fn guarded_tick(self: &Arc<Self>, reconcile: bool) {
        let me = self.clone();
        match tokio::spawn(async move { me.tick_once(reconcile).await }).await {
            Err(e) if e.is_panic() => (self.log)("engine: shadow tick panicked; continuing".into()),
            _ => {}
        }
    }

    /// Ticks until `shutdown`: a reconcile at start and every interval, a drain on a nudge
    /// or when queued work becomes due (`next_wake_in`). The prune runs at start and hourly
    /// in its own task.
    pub async fn run(self: Arc<Self>, shutdown: Shutdown) {
        let pruner = self.clone();
        let prune_stop = shutdown.clone();
        tokio::spawn(async move {
            loop {
                let me = pruner.clone();
                match tokio::spawn(async move { me.prune_once().await }).await {
                    Ok(Err(e)) => (pruner.log)(format!("engine: prune: {e}")),
                    Err(e) if e.is_panic() => (pruner.log)("engine: prune panicked".into()),
                    _ => {}
                }
                tokio::select! {
                    () = tokio::time::sleep(PRUNE_EVERY) => {}
                    () = prune_stop.wait() => return,
                }
            }
        });
        // What the old poller already did for the rules already on the engine, before the
        // first pass may act.
        let backfilled = self.rules.backfill_all().await.backfilled;
        if backfilled > 0 {
            (self.log)(format!("engine: backfilled {backfilled} marks and sends"));
        }
        let mut next_reconcile = tokio::time::Instant::now();
        loop {
            let reconcile = tokio::time::Instant::now() >= next_reconcile;
            if reconcile {
                let every = self.reconcile_every().await;
                next_reconcile = tokio::time::Instant::now() + every;
                self.runtime.note_next_reconcile(
                    self.clock.now() + time::Duration::try_from(every).unwrap_or_default(),
                );
            }
            self.guarded_tick(reconcile).await;
            let now = tokio::time::Instant::now();
            let wake = now
                + self
                    .next_wake_in(next_reconcile.saturating_duration_since(now))
                    .await;
            tokio::select! {
                () = tokio::time::sleep_until(wake) => {}
                () = self.handle.engine_nudged() => {}
                () = shutdown.wait() => return,
            }
        }
    }
}
