//! The jobs, subscribers and startup steps every server built with `ServerBuilder` runs:
//! what `axl serve` started by hand before the builder existed.

use std::sync::Arc;

use super::context::ScopeContext;
use super::job::{Job, JobContext, JobError, JobSpec};
use super::subscriber::{EventSubscriber, Source, SubscriberError, SubscriberSpec};
use crate::events::Event;
use crate::http::AppState;

/// Session handoff after a finished task (`HandoffService::on_event`).
pub(crate) const HANDOFF: &str = "handoff";
/// Clears the settings cache on `SettingsChanged`.
pub(crate) const SETTINGS_CACHE: &str = "settings-cache";
/// The daily check of the GitHub App's settings (`github_app_sync`).
pub(crate) const GITHUB_APP_CHECKS: &str = "github-app-checks";
/// The hourly forge webhook log prune.
pub(crate) const FORGE_WEBHOOK_PRUNE: &str = "forge-webhook-prune";
/// Writes the forge webhook's buffered health counts (`WebhookHealthBuffer`).
pub(crate) const WEBHOOK_HEALTH_FLUSH: &str = "webhook-health-flush";
/// Works the forge webhook's queued deliveries (`forge::drain_webhook_deliveries`).
pub(crate) const WEBHOOK_DELIVERIES: &str = "webhook-deliveries";
/// Server-owned: the leader campaign and the scheduled work it runs while leading.
pub(crate) const LEADER: &str = "leader";
/// Server-owned: the metrics listener.
pub(crate) const METRICS: &str = "metrics";
/// Server-owned, once at start: bound installations' repositories become projects.
pub(crate) const GITHUB_REPOSITORIES: &str = "github-repositories";
/// Embeds findings notes when a provider is configured (`service::embeddings`).
pub(crate) const FINDINGS_EMBEDDINGS: &str = "findings-embeddings";

/// Releases stale holders (`work.stall_release_hours`, `service::stalls::release_pass`).
pub(crate) const LIFECYCLE_STALLS: &str = "lifecycle-stalls";
/// How often `LIFECYCLE_STALLS` runs.
const STALLS_EVERY: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Rebuilds the task timeline's spans from history (`Store::backfill_task_spans`).
pub(crate) const TASK_SPANS_BACKFILL: &str = "task-spans-backfill";
/// How often `TASK_SPANS_BACKFILL` checks for work; once done, a run is one read.
const SPANS_BACKFILL_EVERY: std::time::Duration = std::time::Duration::from_secs(10 * 60);
/// Tasks per backfill batch.
const SPANS_BACKFILL_BATCH: u32 = 200;

/// Ends lapsed and overdue fleet runs, settles them and queues retries
/// (`service::fleet::FleetService::pass`).
pub(crate) const FLEET_SCHEDULER: &str = "fleet-scheduler";
/// How often `FLEET_SCHEDULER` runs.
const FLEET_EVERY: std::time::Duration = std::time::Duration::from_secs(15);
/// How often a scheduler prunes fleet logs.
const FLEET_PRUNE_EVERY: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Syncs the workspace config repo (`service::config_sync`).
pub(crate) const CONFIG_SYNC: &str = "config-sync";
/// Delivers public events to approved event sinks (`service::event_sinks`).
pub(crate) const EVENT_SINKS: &str = "event-sinks";

/// Names an extension cannot register.
pub(crate) const RESERVED: [&str; 15] = [
    HANDOFF,
    WEBHOOK_HEALTH_FLUSH,
    WEBHOOK_DELIVERIES,
    SETTINGS_CACHE,
    GITHUB_APP_CHECKS,
    FORGE_WEBHOOK_PRUNE,
    LEADER,
    METRICS,
    GITHUB_REPOSITORIES,
    FINDINGS_EMBEDDINGS,
    LIFECYCLE_STALLS,
    TASK_SPANS_BACKFILL,
    FLEET_SCHEDULER,
    CONFIG_SYNC,
    EVENT_SINKS,
];

/// The built-in subscribers, registered by `ServerBuilder::new`.
pub(crate) fn subscribers() -> Vec<SubscriberSpec> {
    vec![
        SubscriberSpec::new(HANDOFF, Source::Local, Arc::new(HandoffSubscriber)),
        SubscriberSpec::new(SETTINGS_CACHE, Source::All, Arc::new(SettingsCache)),
    ]
}

/// A lagged subscriber skips what it missed (a missed finished task just asks for no
/// handoff), as `HandoffService::spawn_subscriber` does.
struct HandoffSubscriber;

#[async_trait::async_trait]
impl EventSubscriber for HandoffSubscriber {
    async fn on_event(&self, ctx: &ScopeContext, event: &Event) -> Result<(), SubscriberError> {
        if let Err(err) = ctx.state.handoff.on_event(event).await {
            eprintln!("axl: handoff after a task change failed: {err}");
        }
        Ok(())
    }
}

/// As `service::settings::spawn_cache_subscriber`: a lag clears the cache too.
struct SettingsCache;

#[async_trait::async_trait]
impl EventSubscriber for SettingsCache {
    fn wants(&self, event: &Event) -> bool {
        matches!(event, Event::SettingsChanged { .. })
    }

    async fn on_event(&self, ctx: &ScopeContext, _: &Event) -> Result<(), SubscriberError> {
        ctx.state.cache.clear_settings();
        Ok(())
    }

    async fn resync(&self, ctx: &ScopeContext) -> Result<(), SubscriberError> {
        ctx.state.cache.clear_settings();
        Ok(())
    }
}

struct AppChecks(AppState);

#[async_trait::async_trait]
impl Job for AppChecks {
    async fn run(&self, _: JobContext) -> Result<(), JobError> {
        let s = &self.0;
        if let Some(resolver) = &s.credentials {
            crate::service::github_app_sync::check_and_record(
                resolver,
                &*s.store,
                &*s.clock,
                &s.app_drift,
            )
            .await;
        }
        Ok(())
    }
}

struct WebhookPrune(AppState);

#[async_trait::async_trait]
impl Job for WebhookPrune {
    async fn run(&self, _: JobContext) -> Result<(), JobError> {
        let s = &self.0;
        if let Err(e) = crate::service::forge_webhooks::prune_once(
            &*s.store,
            s.clock.now(),
            s.config.engine_log_retention_days,
        )
        .await
        {
            eprintln!("axl: webhook log prune: {e}");
        }
        Ok(())
    }
}

/// Per scope, on every replica (each buffers the deliveries it took): writes the buffered
/// webhook health counts every `WEBHOOK_HEALTH_FLUSH_EVERY`, and once more when the server
/// shuts down (`Server::serve` writes again after the requests drained, for what they
/// counted after this). A failed write is logged and kept for the next one.
struct WebhookHealthFlush;

#[async_trait::async_trait]
impl Job for WebhookHealthFlush {
    async fn run(&self, ctx: JobContext) -> Result<(), JobError> {
        let Some(scope) = ctx.scope else {
            return Ok(());
        };
        let s = &scope.state;
        loop {
            let stopping = tokio::select! {
                () = ctx.cancel.wait() => true,
                () = tokio::time::sleep(
                    crate::service::forge_webhooks::WEBHOOK_HEALTH_FLUSH_EVERY,
                ) => false,
            };
            if let Err(e) = s.webhook_health.flush(&*s.store).await {
                eprintln!("axl: webhook health: {e}");
            }
            if stopping {
                return Ok(());
            }
        }
    }
}

/// Per scope, on every replica: drains the scope's queued forge deliveries when a request
/// on this replica queued one (`AppState::webhook_wake`), and every `WEBHOOK_DRAIN_POLL`
/// for those queued elsewhere or due for a retry. Claims are leased, so replicas share the
/// queue; a failed pass is logged and the next one tries again.
struct WebhookDeliveries;

#[async_trait::async_trait]
impl Job for WebhookDeliveries {
    async fn run(&self, ctx: JobContext) -> Result<(), JobError> {
        let Some(scope) = ctx.scope else {
            return Ok(());
        };
        let s = &scope.state;
        loop {
            if let Err(e) = crate::http::forge::drain_webhook_deliveries(s).await {
                eprintln!("axl: forge webhook deliveries: {e}");
            }
            tokio::select! {
                () = ctx.cancel.wait() => return Ok(()),
                () = s.webhook_wake.notified() => {}
                () = tokio::time::sleep(crate::http::forge::WEBHOOK_DRAIN_POLL) => {}
            }
        }
    }
}

/// Every 10 minutes per scope, on workers: the stall release pass and the closed-PR notes
/// (`service::delivery::stuck`). The writes are guarded, so workers that run it together
/// change each task once.
struct Stalls;

#[async_trait::async_trait]
impl Job for Stalls {
    async fn run(&self, ctx: JobContext) -> Result<(), JobError> {
        let Some(scope) = ctx.scope else {
            return Ok(());
        };
        let s = &scope.state;
        crate::service::stalls::release_pass(&*s.store, &s.tasks, s.clock.now()).await?;
        // Delivering tasks whose every PR closed unmerged: one note and wake each.
        s.delivery.closed_pr_pass().await?;
        Ok(())
    }
}

/// Every 15 s per scope, on workers; the writes are guarded on status and epoch, so workers
/// that run it together change each run once. Logs are pruned at most hourly per scope and
/// process.
struct FleetScheduler {
    prunes: PruneClock,
}

#[async_trait::async_trait]
impl Job for FleetScheduler {
    async fn run(&self, ctx: JobContext) -> Result<(), JobError> {
        let Some(scope) = ctx.scope else {
            return Ok(());
        };
        let prune = self.prunes.due(scope.id(), std::time::Instant::now());
        if let Err(e) = crate::http::fleet::service(&scope.state).pass(prune).await {
            eprintln!("axl: fleet scheduler: {e}");
        }
        Ok(())
    }
}

/// When each scope last pruned its fleet logs: one job instance serves every scope, so the
/// hourly interval is kept per scope, not shared.
#[derive(Default)]
struct PruneClock {
    last: std::sync::Mutex<
        std::collections::HashMap<Option<crate::domain::ScopeId>, std::time::Instant>,
    >,
}

impl PruneClock {
    /// Whether `scope`'s prune is due at `now`; recorded as done when it is.
    fn due(&self, scope: Option<crate::domain::ScopeId>, now: std::time::Instant) -> bool {
        let mut last = self.last.lock().unwrap_or_else(|p| p.into_inner());
        let due = last
            .get(&scope)
            .is_none_or(|t| now.duration_since(*t) >= FLEET_PRUNE_EVERY);
        if due {
            last.insert(scope, now);
        }
        due
    }
}

/// Per scope, on workers: a queued push, else the hourly re-read, of the workspace repo
/// (`ConfigSyncService::tick`) and of each project's repo (`tick_projects`).
struct ConfigSync;

#[async_trait::async_trait]
impl Job for ConfigSync {
    async fn run(&self, ctx: JobContext) -> Result<(), JobError> {
        let Some(scope) = ctx.scope else {
            return Ok(());
        };
        let s = &scope.state;
        let service = crate::service::config_sync::ConfigSyncService::new(
            s.store.clone(),
            s.clock.clone(),
            Arc::new(crate::http::registry_admin::read_forge(s)),
        )
        .with_events(s.bus.clone());
        // A failed read is recorded on the binding; the next run tries again.
        let unhealthy_every = s.config.engine_reconcile.min(s.config.github.poll);
        if let Err(e) = service.tick(unhealthy_every).await {
            eprintln!("axl: config sync: {}: {e}", e.class());
        }
        // Each project's own `.axle/config.toml`: a queued push, else the hourly re-read.
        if let Err(e) = service.tick_projects(unhealthy_every).await {
            eprintln!("axl: config sync: projects: {}: {e}", e.class());
        }
        Ok(())
    }
}

/// Per scope, on workers: each sink is leased for its pass, so workers that run it together
/// send each event once. One `Remote` per scope is kept, so its rate limit holds across
/// passes.
#[derive(Default)]
struct EventSinks {
    remotes: std::sync::Mutex<
        std::collections::HashMap<
            Option<crate::domain::ScopeId>,
            Arc<crate::service::registry::remote::Remote>,
        >,
    >,
}

#[async_trait::async_trait]
impl Job for EventSinks {
    async fn run(&self, ctx: JobContext) -> Result<(), JobError> {
        let Some(scope) = ctx.scope else {
            return Ok(());
        };
        let s = &scope.state;
        let remote = self
            .remotes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(scope.id())
            .or_insert_with(|| {
                Arc::new(crate::service::registry::remote::Remote::new(
                    s.store.clone(),
                    s.clock.clone(),
                    s.config.secret_key.clone(),
                ))
            })
            .clone();
        let service = crate::service::event_sinks::EventSinkService::new(
            s.store.clone(),
            s.clock.clone(),
            remote,
            scope.id().map(|id| id.to_string()).unwrap_or_default(),
        );
        if let Err(e) = service.tick().await {
            eprintln!("axl: event sinks: {e}");
        }
        Ok(())
    }
}

/// Per scope, on workers, in the background: never holds up startup. Each batch's writes
/// are idempotent, so workers that run it together write each span once; progress is
/// stored, so a restart resumes.
struct SpansBackfill;

#[async_trait::async_trait]
impl Job for SpansBackfill {
    async fn run(&self, ctx: JobContext) -> Result<(), JobError> {
        let Some(scope) = ctx.scope else {
            return Ok(());
        };
        let s = &scope.state;
        let mut tasks = 0;
        while !ctx.cancel.is_triggered() {
            let batch = s
                .store
                .backfill_task_spans(SPANS_BACKFILL_BATCH, s.clock.now())
                .await?;
            tasks += batch.tasks;
            if batch.done {
                if tasks > 0 {
                    eprintln!("axl: task spans: rebuilt from the history of {tasks} task(s); done");
                }
                break;
            }
            eprintln!("axl: task spans: rebuilt from the history of {tasks} task(s) so far");
        }
        Ok(())
    }
}

/// What the startup steps found: the built-in jobs to run and the one-off work to start.
pub(crate) struct Startup {
    pub(crate) jobs: Vec<JobSpec>,
    pub(crate) repositories: Option<crate::service::forge_projects::ForgeProjectService>,
}

/// The startup steps of a scope's state (run by `Server::start`): says which GitHub
/// credentials and forge webhooks it has, binds the App's installations (15 s at most), and
/// picks the built-in jobs that apply.
pub(crate) async fn startup(state: &AppState) -> Startup {
    let mut jobs = Vec::new();
    let repositories = github_credentials(state).await;
    if state.credentials.is_some() {
        jobs.push(JobSpec::every(
            GITHUB_APP_CHECKS,
            crate::service::github_app_sync::CHECK_EVERY,
            Arc::new(AppChecks(state.clone())),
        ));
    }
    if forge_webhooks(state).await {
        jobs.push(JobSpec::every(
            FORGE_WEBHOOK_PRUNE,
            crate::service::forge_webhooks::WEBHOOK_PRUNE_EVERY,
            Arc::new(WebhookPrune(state.clone())),
        ));
    }
    jobs.push(JobSpec::looping(WEBHOOK_HEALTH_FLUSH, Arc::new(WebhookHealthFlush)).per_scope());
    jobs.push(JobSpec::looping(WEBHOOK_DELIVERIES, Arc::new(WebhookDeliveries)).per_scope());
    // Off until a provider is configured: each run reads the settings, so turning it on
    // needs no restart.
    jobs.push(
        JobSpec::every(
            FINDINGS_EMBEDDINGS,
            crate::service::embeddings::JOB_EVERY,
            Arc::new(crate::service::embeddings::EmbedJob),
        )
        .on_workers()
        .per_scope(),
    );
    jobs.push(
        JobSpec::every(LIFECYCLE_STALLS, STALLS_EVERY, Arc::new(Stalls))
            .on_workers()
            .per_scope(),
    );
    jobs.push(
        JobSpec::every(
            FLEET_SCHEDULER,
            FLEET_EVERY,
            Arc::new(FleetScheduler {
                prunes: PruneClock::default(),
            }),
        )
        .on_workers()
        .per_scope(),
    );
    jobs.push(
        JobSpec::every(
            TASK_SPANS_BACKFILL,
            SPANS_BACKFILL_EVERY,
            Arc::new(SpansBackfill),
        )
        .on_workers()
        .per_scope(),
    );
    // Every worker runs it: a sync holds the binding's lease, and an unchanged blob is a
    // no-op.
    jobs.push(
        JobSpec::every(
            CONFIG_SYNC,
            crate::service::config_sync::POLL,
            Arc::new(ConfigSync),
        )
        .on_workers()
        .per_scope(),
    );
    jobs.push(
        JobSpec::every(
            EVENT_SINKS,
            crate::service::event_sinks::EVERY,
            Arc::new(EventSinks::default()),
        )
        .on_workers()
        .per_scope(),
    );
    Startup { jobs, repositories }
}

/// Says which GitHub credentials the server has (never their text) and reads the App's
/// installations once (15 s at most, so a slow GitHub cannot hold up startup). Returns the
/// repository reconcile to run in the background when an App is configured; the leader
/// refreshes installations and projects hourly (`AppState::leader_tasks`). The App's
/// settings check (`GITHUB_APP_CHECKS`) runs whenever a resolver exists.
async fn github_credentials(
    state: &AppState,
) -> Option<crate::service::forge_projects::ForgeProjectService> {
    use crate::delivery::github::resolver::Binding;
    use crate::service::forge_credentials::{ForgeCredentialService, error_class};
    let Some(resolver) = state.credentials.clone() else {
        eprintln!("axl: GitHub credentials: none");
        return None;
    };
    let mut parts = Vec::new();
    let app = resolver.app().await;
    let stored = resolver
        .store()
        .list_forge_credentials()
        .await
        .unwrap_or_default();
    match &app {
        Ok(Some(a)) => {
            let from = if resolver.env_app() { "env" } else { "stored" };
            let binding = match resolver.binding() {
                Binding::Auto => "binding auto",
                Binding::SignedState => "binding signed state",
            };
            parts.push(format!("App {} ({from}, {binding})", a.app_id));
        }
        Ok(None) => {}
        Err(e) => parts.push(format!("App: {e}")),
    }
    let pats: Vec<&str> = stored
        .iter()
        .filter(|c| {
            c.kind == crate::store::ForgeCredentialKind::Pat
                && c.forge != crate::service::embeddings::FORGE
        })
        .map(|c| c.purpose.as_str())
        .collect();
    if !pats.is_empty() {
        if resolver.secret_key().is_some() {
            parts.push(format!("stored tokens: {}", pats.join(", ")));
        } else {
            parts.push("stored tokens: present but AXL_SECRET_KEY is not set".to_string());
        }
    }
    let env = resolver.env_tokens();
    let vars: Vec<&str> = [
        env.read.as_ref().map(|_| "AXL_GITHUB_TOKEN"),
        env.merge.as_ref().map(|_| "AXL_GITHUB_MERGE_TOKEN"),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !vars.is_empty() {
        parts.push(format!("env: {}", vars.join(", ")));
    }
    if parts.is_empty() {
        parts.push("none".to_string());
    }
    eprintln!("axl: GitHub credentials: {}", parts.join(" · "));
    if !matches!(app, Ok(Some(_))) {
        return None;
    }
    let service = Arc::new(ForgeCredentialService::new(
        state.store.clone(),
        state.clock.clone(),
        resolver,
    ));
    match tokio::time::timeout(
        std::time::Duration::from_secs(15),
        service.sync_installations(),
    )
    .await
    {
        Ok(Ok(r)) => eprintln!(
            "axl: GitHub App: {} installation(s) bound{}",
            r.bound + r.refreshed,
            if r.unbound.is_empty() {
                String::new()
            } else {
                format!(", {} unbound", r.unbound.len())
            }
        ),
        Ok(Err(e)) => eprintln!("axl: GitHub App: sync: {}: {e}", error_class(&e)),
        Err(_) => eprintln!("axl: GitHub App: sync: timed out; retrying hourly"),
    }
    Some(
        crate::service::forge_projects::ForgeProjectService::new(
            state.store.clone(),
            state.clock.clone(),
            service.resolver().clone(),
        )
        .with_events(state.bus.clone()),
    )
}

/// The one-off repository reconcile `github_credentials` returned.
pub(crate) async fn reconcile_repositories(
    projects: crate::service::forge_projects::ForgeProjectService,
) {
    if let Err(e) = projects.reconcile_all().await {
        eprintln!(
            "axl: GitHub App: repositories: {}",
            crate::service::forge_credentials::error_class(&e)
        );
    }
}

/// Says whether the forge webhook endpoint can verify anything (the App's webhook secret, or
/// projects' hook secrets under `AXL_SECRET_KEY`); `true` when its log prune should run.
async fn forge_webhooks(state: &AppState) -> bool {
    let app_secret = match &state.credentials {
        Some(r) => matches!(r.webhook_secret().await, Ok(Some(_))),
        None => false,
    };
    let hooks = state.config.secret_key.is_some();
    if !app_secret && !hooks {
        eprintln!("axl: forge webhooks: off (no App webhook secret, no AXL_SECRET_KEY)");
        return false;
    }
    let mut with = Vec::new();
    if app_secret {
        with.push("the App's webhook secret");
    }
    if hooks {
        with.push("project hook secrets (?hook=)");
    }
    eprintln!(
        "axl: forge webhooks: POST /v1/forge/github/webhook, verified with {}{}",
        with.join(" and "),
        if state.github.is_some() {
            ""
        } else {
            "; the engine is off (no GitHub credential), so deliveries are only counted"
        }
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_scope_prunes_on_its_own_hour() {
        let clock = PruneClock::default();
        let (a, b) = (
            Some(crate::domain::ScopeId::new()),
            Some(crate::domain::ScopeId::new()),
        );
        let t0 = std::time::Instant::now();
        assert!(clock.due(a, t0));
        assert!(clock.due(b, t0), "another scope still prunes");
        assert!(!clock.due(a, t0 + std::time::Duration::from_secs(60)));
        assert!(clock.due(a, t0 + FLEET_PRUNE_EVERY));
        assert!(!clock.due(b, t0 + std::time::Duration::from_secs(60)));
    }
}
