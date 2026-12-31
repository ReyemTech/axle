//! The delivery engine's loop: the reconcile timer, nudges and webhook wakes, the drain
//! (observe, store the snapshot, project it into Axle's rows), the rule pass (decide, perform
//! the actions of the rules the engine owns, record the rest) and the hourly prune. It runs
//! whenever a GitHub credential is configured; it is the only system that tracks delivery.
//! It attaches the state's `EngineRuntime` (start, last reconcile, budgets) and sends one
//! `EngineActivity` hint per busy tick.

use std::sync::Arc;
use std::time::Duration;

use super::github::{GithubForge, GithubForgeOptions};
use super::handle::EngineHandle;
use super::log::{LogSink, stderr_log};
use super::model::{ForgeKind, ForgeRepo};
use super::observe::Observer;
use super::project::Projector;
use super::queue::{enqueue_nudge, enqueue_reconcile};
use super::review::Codex;
use super::rules::RulePass;
use super::status::EngineRuntime;
use crate::clock::Clock;
use crate::http::{AppState, Shutdown};
use crate::service::delivery::DeliveryService;
use crate::service::task_sources::{TaskSourceAdapter, TaskSourceService};
use crate::store::{ENGINE_PRUNE_BATCH, EnginePruned, Store, StoreResult};

/// Requests in flight at once on the engine's credential.
pub const ENGINE_CONCURRENCY: usize = 4;
/// How often the engine log is pruned.
pub const PRUNE_EVERY: Duration = Duration::from_secs(3600);
/// The shortest wait between ticks for queued work, so an item already due (one a drain
/// could not finish, or a past-due retry) cannot spin the loop.
pub const MIN_WAKE: Duration = Duration::from_secs(1);

/// The oldest snapshot of an open PR the rule pass decides on: twice the reconcile interval
/// (`AXL_ENGINE_RECONCILE_SECS`, the longest gap between two reads of an open PR), so one
/// missed reconcile is tolerated and a drain that keeps failing stops the rules from acting
/// on what they saw before it.
pub fn max_snapshot_age(reconcile: Duration) -> time::Duration {
    time::Duration::try_from(reconcile.saturating_mul(2)).unwrap_or(time::Duration::minutes(20))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TickReport {
    pub enqueued: usize,
    pub finished: usize,
    pub failed: usize,
    /// PRs the rule pass decided on.
    pub decided: usize,
}

pub struct Engine {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    delivery: Arc<DeliveryService>,
    /// Settles follow-up rounds left open on merged or closed PRs at each reconcile.
    tasks: Arc<crate::service::tasks::TaskService>,
    forge: Arc<GithubForge>,
    observer: Observer,
    rules: RulePass,
    host: String,
    /// This server's host name and `AXL_ROLE`, stored with each reconcile pass.
    server_host: String,
    role: &'static str,
    reconcile: Duration,
    /// The reconcile interval while webhooks are not healthy (`AXL_GITHUB_POLL_SECS`).
    fallback: Duration,
    retention_days: u32,
    handle: EngineHandle,
    metrics: Arc<crate::metrics::Metrics>,
    log: LogSink,
    runtime: EngineRuntime,
    bus: crate::events::EventBus,
    task_source: crate::delivery::github::task_sources::GithubTaskSource,
    /// `work.triggers`' `ci_failed` rules; the reconcile pass is their catch-up.
    event_rules: crate::delivery::github::event_rules::GithubEventRules,
}

impl Engine {
    /// `None` without a GitHub credential (`state.github`).
    pub fn from_state(state: &AppState) -> Option<Self> {
        let github = state.github.as_ref()?;
        let forge = Arc::new(
            GithubForge::new(
                state.config.github.api_url.clone(),
                github.read.clone(),
                state.clock.clone(),
                GithubForgeOptions {
                    concurrency: ENGINE_CONCURRENCY,
                    // Until the first tick reads `delivery.github_budget_percent`.
                    budget_percent: Some(crate::settings::DEFAULT_GITHUB_BUDGET_PERCENT),
                },
            )
            .with_metrics(state.metrics.clone()),
        );
        let host = forge.host().to_string();
        state
            .engine
            .attach(state.clock.now(), host.clone(), forge.clone());
        let handle = state.engine_handle.clone().unwrap_or_default();
        let log = stderr_log();
        let write: Arc<dyn crate::delivery::github::credentials::GithubCredentials> = Arc::new(
            crate::delivery::github::credentials::ByPurpose(github.clone()),
        );
        // Writes go with the merge-purpose credential (App or token, per repo), effects
        // through the delivery service.
        let writer = Arc::new(
            crate::delivery::github::client::GithubClient::new(
                state.config.github.api_url.clone(),
                write.clone(),
                state.store.clone(),
                state.clock.clone(),
            )
            .with_metrics(state.metrics.clone()),
        );
        let task_source = crate::delivery::github::task_sources::GithubTaskSource::new(
            state.store.clone(),
            writer.clone(),
            Arc::new(TaskSourceService::new(
                state.store.clone(),
                state.tasks.clone(),
            )),
            state.clock.clone(),
            host.clone(),
        );
        let event_rules = crate::delivery::github::event_rules::GithubEventRules::new(
            state.store.clone(),
            writer.clone(),
            state.tasks.clone(),
            state.messages.clone(),
            state.clock.clone(),
        );
        // Remote registry facts and actions share one signed, guarded, rate-limited client.
        let remote = Arc::new(crate::service::registry::remote::Remote::new(
            state.store.clone(),
            state.clock.clone(),
            state.config.secret_key.clone(),
        ));
        let mut action_handlers = (*state.action_handlers).clone();
        action_handlers
            .register(Arc::new(super::labels::PullRequestLabelHandler::new(
                writer.clone(),
                state.store.clone(),
                state.clock.clone(),
            )))
            .expect("Axle's pull-request label action kind is reserved");
        action_handlers
            .register(Arc::new(super::checklist::PrChecklistHandler::new(
                writer.clone(),
                state.store.clone(),
                state.clock.clone(),
            )))
            .expect("Axle's pull-request checklist action kind is reserved");
        action_handlers
            .register(Arc::new(
                super::registry_handler::RegistryHandler::new(
                    state.store.clone(),
                    state.clock.clone(),
                    writer.clone(),
                    state.delivery.clone(),
                )
                .with_remote(remote.clone()),
            ))
            .expect("Axle's registry action kind is reserved");
        let action_handlers = Arc::new(action_handlers);
        let performer = Arc::new(
            super::perform::ServicePerformer::new(
                state.delivery.clone(),
                Some(writer.clone()),
                action_handlers.clone(),
            )
            .with_tasks(state.tasks.clone()),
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
        .with_lifecycle(state.lifecycle.clone())
        .with_handlers(action_handlers)
        .with_live(performer)
        .with_max_snapshot_age(max_snapshot_age(state.config.engine_reconcile))
        // Compare reads (the read credential) for `stack_order`'s rebase proof.
        .with_ancestry(writer.clone())
        // Re-reads an unlinked stack parent the newest repository read did not refresh.
        .with_forge(forge.clone());
        let projector = Projector::new(state.delivery.clone(), Arc::new(Codex))
            .with_forge(forge.clone())
            // Rebuilds and pushes a cleanly restackable child (`delivery.auto_restack`).
            .with_restacker(writer.clone())
            .with_tasks(state.tasks.clone())
            .with_handle(handle.clone())
            .with_events(state.bus.clone());
        let observer = Observer::new(
            state.store.clone(),
            state.clock.clone(),
            forge.clone(),
            log.clone(),
        )
        // The registry's fact observer first, so no embedder's extension takes its key.
        .with_extensions(
            std::iter::once(
                Arc::new(crate::service::registry::remote::RegistryFacts::new(
                    remote,
                    state.clock.clone(),
                )) as Arc<dyn super::extend::ObserverExtension>,
            )
            .chain(state.observer_extensions.iter().cloned())
            .collect(),
        )
        .with_projector(Arc::new(projector));
        Some(Self {
            rules,
            store: state.store.clone(),
            clock: state.clock.clone(),
            delivery: state.delivery.clone(),
            tasks: state.tasks.clone(),
            forge,
            observer,
            host,
            server_host: crate::bridge::short_hostname(),
            role: state.config.role.name(),
            reconcile: state.config.engine_reconcile,
            fallback: state.config.github.poll,
            retention_days: state.config.engine_log_retention_days,
            handle,
            metrics: state.metrics.clone(),
            log,
            runtime: state.engine.clone(),
            bus: state.bus.clone(),
            task_source,
            event_rules,
        })
    }

    /// The handle the server nudges and reads (Recheck now, candidates, token expiry).
    pub fn handle(&self) -> &EngineHandle {
        &self.handle
    }

    /// Re-applies each project's current stages once, through the same guarded path as a
    /// settings save, which repairs delivering tasks already parked at their final stage
    /// (the old poller did this once per process). How many projects it repaired.
    pub async fn repair_final_stages(&self) -> usize {
        let deliveries = match self.store.list_project_delivery().await {
            Ok(d) => d,
            Err(e) => {
                (self.log)(format!("engine: read delivery settings: {e}"));
                return 0;
            }
        };
        let mut done = 0;
        for d in deliveries.iter().filter(|d| !d.stages.is_empty()) {
            match self.delivery.reconcile_final_stages(d.project_id).await {
                Ok(_) => done += 1,
                Err(e) => (self.log)(format!(
                    "engine: reconcile final delivery stage for {}: {e}",
                    d.project_id
                )),
            }
        }
        done
    }

    /// Completes live tasks whose delivery finished (`DeliveryService::complete_released`);
    /// a failure is logged. How many it completed.
    pub async fn complete_released(&self) -> usize {
        match Box::pin(self.delivery.complete_released()).await {
            Ok(n) => n,
            Err(e) => {
                (self.log)(format!("engine: complete released tasks: {e}"));
                0
            }
        }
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

    /// Re-reads `delivery.github_budget_percent` (settings are cached for up to 30 s, and
    /// dropped on a write in this process) and hands it to the transport, so a change
    /// applies from the next request. Work the share already capped waits for GitHub's
    /// reset. A failed read keeps the percents it had.
    pub async fn refresh_budget_percents(&self) {
        match super::budget::BudgetPercents::load(&*self.store, self.clock.now()).await {
            Ok(p) => self.forge.transport().set_percents(p),
            Err(e) => (self.log)(format!("engine: read the GitHub budget share: {e}")),
        }
    }

    fn reconcile_gap(&self) -> time::Duration {
        time::Duration::try_from(self.reconcile).unwrap_or(time::Duration::minutes(10))
    }

    /// Enqueues a reconcile when `reconcile`, enqueues each pending nudge, drains, then runs
    /// the rule pass.
    pub async fn tick_once(&self, reconcile: bool) -> TickReport {
        let _timer = self
            .metrics
            .tick_timer(crate::metrics::TickLoop::DeliveryEngine);
        let mut report = TickReport::default();
        // A step that failed (and was logged) counts the tick in `axl_tick_errors_total`;
        // a failed job is the queue's to retry, not a tick error.
        let mut errored = false;
        let now = self.clock.now();
        if reconcile {
            match enqueue_reconcile(&*self.store, &self.host, now).await {
                Ok(n) => {
                    report.enqueued += n;
                    self.runtime.note_reconcile(now, n);
                }
                Err(e) => {
                    errored = true;
                    (self.log)(format!("engine: enqueue reconcile: {e}"));
                }
            }
            if let Err(e) = self.task_source.reconcile().await {
                errored = true;
                (self.log)(format!("engine: reconcile task sources: {e}"));
            }
            if let Err(e) = self.event_rules.reconcile().await {
                errored = true;
                (self.log)(format!("engine: reconcile ci_failed rules: {e}"));
            }
            // Stored, so a replica that does not run the engine (a web pod) can tell it runs.
            let pass = crate::store::EnginePass {
                at: now,
                host: self.server_host.clone(),
                role: self.role.to_string(),
            };
            if let Err(e) = self.store.record_engine_pass(&pass).await {
                errored = true;
                (self.log)(format!("engine: record pass: {e}"));
            }
            if let Err(e) = Box::pin(self.delivery.complete_released()).await {
                errored = true;
                (self.log)(format!("engine: complete released tasks: {e}"));
            }
        }
        for repo in self.handle.take_nudges() {
            let repo = ForgeRepo {
                forge: ForgeKind::Github,
                host: self.host.clone(),
                path: repo.to_string(),
            };
            match enqueue_nudge(&*self.store, &repo, crate::store::WorkOrigin::Manual, now).await {
                Ok(_) => report.enqueued += 1,
                Err(e) => {
                    errored = true;
                    (self.log)(format!("engine: enqueue nudge: {e}"));
                }
            }
        }
        self.refresh_budget_percents().await;
        match self.task_source.drain_effects(20).await {
            Ok(_) => {}
            Err(e) => {
                errored = true;
                (self.log)(format!("engine: process task source effects: {e}"));
            }
        }
        let (finished, failed) = self
            .observer
            .drain(ENGINE_CONCURRENCY, self.reconcile_gap())
            .await;
        report.finished = finished;
        report.failed = failed;
        // A done task whose PR was linked late, before links started delivery themselves,
        // or that was completed while delivery was off and whose PR is still open, goes
        // back to delivering, so this pass's rules act on its PR. Only on a snapshot
        // this tick took (since `now`): an older one may miss a merge or close.
        // Boxed: the leader loop's stack is tight.
        match Box::pin(self.delivery.resume_late_links(now)).await {
            Ok(moved) => {
                for t in moved {
                    (self.log)(format!(
                        "engine: delivery resumed for {}: an open PR linked late or while delivery was off",
                        t.id
                    ));
                }
            }
            Err(e) => {
                errored = true;
                (self.log)(format!("engine: resume late links: {e}"));
            }
        }
        // The follow-up guard before every rule pass, so a pause it sets holds this pass's
        // merges: merges can change without a finished job (a failed observation keeps what
        // it read before the error) and so can its settings. A guard that could not judge
        // holds the whole pass (fail closed: it may be the one that pauses auto-merge).
        let guarded = match Box::pin(self.delivery.auto_merge_guard()).await {
            Ok(_) => true,
            Err(e) => {
                errored = true;
                (self.log)(format!("engine: auto-merge guard: {e}; rule pass held"));
                false
            }
        };
        if guarded {
            report.decided = self.rules.run().await.prs;
        }
        // A follow-up round its creator left open on a PR that ended meanwhile: no
        // projection reaches a terminal PR again. Boxed: the leader loop's stack is tight.
        if reconcile
            && let Err(e) = Box::pin(self.delivery.sweep_ended_followups(&self.tasks)).await
        {
            errored = true;
            (self.log)(format!("engine: sweep ended follow-ups: {e}"));
        }
        // Stored, not only kept here, so every replica's UI shows it; written on a change.
        if let Some(at) = self.forge.transport().token_expires()
            && self.handle.token_expires().as_ref() != Some(&at)
        {
            let expiry = at.as_ref().map(|(t, l)| (*t, l.as_str()));
            match self.store.set_github_token_expiry(expiry).await {
                Ok(true) => self.handle.set_token_expires(at),
                Ok(false) => {}
                Err(e) => {
                    errored = true;
                    (self.log)(format!("engine: store token expiry: {e}"));
                }
            }
        }
        if (report.enqueued, report.finished, report.failed) != (0, 0, 0) {
            let hint = crate::events::Event::EngineActivity {
                enqueued: report.enqueued,
                finished: report.finished,
                failed: report.failed,
            };
            if let Err(e) = self.bus.publish(hint).await {
                errored = true;
                (self.log)(format!("engine: publish activity: {e}"));
            }
        }
        if errored {
            self.metrics
                .tick_error(crate::metrics::TickLoop::DeliveryEngine);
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
        // The patch drift counters are kept per day, as long as the log.
        self.store
            .prune_patch_drift(crate::store::webhook_day(before))
            .await?;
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
    async fn guarded_tick(self: &Arc<Self>, reconcile: bool, shutdown: &Shutdown) {
        let me = self.clone();
        let mut tick = tokio::task::JoinSet::new();
        tick.spawn(async move { me.tick_once(reconcile).await });
        tokio::select! {
            result = tick.join_next() => {
                if result.is_some_and(|r| r.is_err_and(|e| e.is_panic())) {
                    (self.log)("engine: tick panicked; continuing".into());
                }
            }
            () = shutdown.wait() => {
                tick.abort_all();
                while tick.join_next().await.is_some() {}
            }
        }
    }

    /// Ticks until `shutdown`: a reconcile at start and every interval, a drain on a nudge
    /// or when queued work becomes due (`next_wake_in`). The prune runs at start and hourly
    /// in its own task.
    pub async fn run(self: Arc<Self>, shutdown: Shutdown) {
        let mut events = self.bus.subscribe();
        let pruner = self.clone();
        let prune_stop = shutdown.clone();
        let mut pruner_task = tokio::task::JoinSet::new();
        pruner_task.spawn(async move {
            loop {
                let me = pruner.clone();
                let mut prune = tokio::task::JoinSet::new();
                prune.spawn(async move { me.prune_once().await });
                tokio::select! {
                    result = prune.join_next() => match result {
                        Some(Ok(Err(e))) => (pruner.log)(format!("engine: prune: {e}")),
                        Some(Err(e)) if e.is_panic() => (pruner.log)("engine: prune panicked".into()),
                        _ => {}
                    },
                    () = prune_stop.wait() => {
                        prune.abort_all();
                        while prune.join_next().await.is_some() {}
                        return;
                    }
                }
                tokio::select! {
                    () = tokio::time::sleep(PRUNE_EVERY) => {}
                    () = prune_stop.wait() => return,
                }
            }
        });
        self.handle.set_running(true);
        self.repair_final_stages().await;
        self.complete_released().await;
        // What a pre-0.2.0 server's poller already did (its review marks, its notes),
        // before the first pass may act.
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
            self.guarded_tick(reconcile, &shutdown).await;
            if shutdown.is_triggered() {
                pruner_task.abort_all();
                while pruner_task.join_next().await.is_some() {}
                return;
            }
            let now = tokio::time::Instant::now();
            let wake = now
                + self
                    .next_wake_in(next_reconcile.saturating_duration_since(now))
                    .await;
            loop {
                tokio::select! {
                    () = tokio::time::sleep_until(wake) => break,
                    () = self.handle.nudged() => break,
                    event = events.recv() => match event {
                        Ok(crate::events::Event::EngineNudge { .. }) => break,
                        Ok(_) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(dropped)) => {
                            (self.log)(format!("engine: missed {dropped} bus event(s)"));
                            break;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            pruner_task.abort_all();
                            while pruner_task.join_next().await.is_some() {}
                            return;
                        },
                    },
                    () = shutdown.wait() => {
                        pruner_task.abort_all();
                        while pruner_task.join_next().await.is_some() {}
                        return;
                    },
                }
            }
        }
    }
}
