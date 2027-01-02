//! The axum server: shared state, bearer-token auth, health probes, the `/v1` API, the MCP
//! endpoint and the web UI.

pub mod admin;
pub mod backup;
pub mod config_admin;
pub mod delivery;
mod effects_admin;
pub mod embeddings_admin;
pub mod engine;
pub mod enroll;
pub mod fleet;
pub mod forge;
pub mod forge_admin;
pub mod install_script;
pub mod knowledge;
pub mod operator;
mod process_metrics;
pub mod rate_limit;
pub mod registry_admin;
pub mod review_jobs;
pub mod scope;
mod sizing;
pub mod sources_admin;
pub mod starting;
pub mod timing;
pub mod v1;

use std::future::{Future, IntoFuture};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;
use tokio::sync::watch;

use crate::clock::Clock;
use crate::config::{ServerConfig, ServerRole};
use crate::domain::{SessionId, TokenId};
use crate::events::EventBus;
use crate::http::rate_limit::{RateLimiter, SharedLimiter};
use crate::service::auth::AuthService;
use crate::service::delivery::DeliveryService;
use crate::service::enroll::EnrollService;
use crate::service::leader::LeaderLease;
use crate::service::messages::MessageService;
use crate::service::tasks::{TaskError, TaskService};
use crate::service::throttle::SessionThrottle;
use crate::service::usage::UsageService;
use crate::service::wake::WakeService;
use crate::store::Store;
use crate::ui::UiState;
use crate::usage::prices::PriceTable;

/// The other scopes' webhook health buffers a state fanned deliveries out to, each with the
/// store it is written to (`AppState::forge_health_targets`).
pub type ForgeHealthTargets = Arc<
    std::sync::Mutex<
        Vec<(
            Arc<crate::service::forge_webhooks::WebhookHealthBuffer>,
            Arc<dyn Store>,
        )>,
    >,
>;

/// Everything a request handler needs; cheap to clone.
#[derive(Clone)]
pub struct AppState {
    pub store: Arc<dyn Store>,
    /// The settings and `account_limits` reads `store` reuses (`store::cache`);
    /// `service::settings::spawn_cache_subscriber` clears it on `SettingsChanged`.
    pub cache: Arc<crate::store::cache::StoreCache>,
    pub clock: Arc<dyn Clock>,
    pub config: Arc<ServerConfig>,
    pub bus: EventBus,
    pub auth: Arc<AuthService>,
    pub messages: Arc<MessageService>,
    pub tasks: Arc<TaskService>,
    pub delivery: Arc<DeliveryService>,
    pub enroll: Arc<EnrollService>,
    /// Machine names: the clash check, the Machines page and renames.
    pub hosts: Arc<crate::service::hosts::HostService>,
    /// The wake router; `serve` runs its ticker (`WakeService::spawn_ticker`).
    pub wake: Arc<WakeService>,
    /// Session handoff; `serve` runs its ticker (`HandoffService::spawn_ticker`).
    pub handoff: Arc<crate::service::handoff::HandoffService>,
    /// Autonomy (resume): `serve` runs its ticker (`AutonomyService::spawn_ticker`).
    pub autonomy: Arc<crate::service::autonomy::AutonomyService>,
    pub usage: Arc<UsageService>,
    /// Fired when the server starts shutting down; long-lived responses (SSE) end on it.
    pub shutdown: Shutdown,
    /// Per-token API limit, in this process's memory (per replica; see `rate_limit`).
    pub rate_limit: Arc<RateLimiter>,
    /// Per-client-IP limit on the unauthenticated `/v1/enroll` and `/v1/login/*` endpoints,
    /// shared by every replica (`rate_buckets`).
    pub enroll_limit: Arc<SharedLimiter>,
    /// Per-hook limit on the signed delivery webhook (60 a minute), shared by every replica.
    pub hook_limit: Arc<SharedLimiter>,
    /// Per-App and per-hook limit on the forge webhook (`forge::FORGE_HOOK_PER_MINUTE`), in
    /// this process's memory (per replica, so N replicas take up to N times the limit).
    pub forge_hook_limit: Arc<RateLimiter<String>>,
    /// The forge webhook's health counts until the `webhook-health-flush` job writes them.
    pub webhook_health: Arc<crate::service::forge_webhooks::WebhookHealthBuffer>,
    /// Other scopes' health buffers this state's forge webhook fanned deliveries out to
    /// (`forge::ForgeScopes`), each with its store, so `flush_webhook_health` writes them too.
    /// The pair, not the `AppState`, so a target never keeps its receiver alive.
    pub forge_health_targets: ForgeHealthTargets,
    /// Wakes this replica's `webhook-deliveries` job when a request queued a delivery.
    pub webhook_wake: Arc<tokio::sync::Notify>,
    /// How a server that serves several scopes hands forge deliveries and install callbacks
    /// to them (`forge::ForgeScopes`); `None`: this scope only.
    pub forge_scopes: Option<Arc<dyn forge::ForgeScopes>>,
    /// The rules the delivery engine runs (`with_engine_rules`; the built-in ones by default).
    pub engine_rules: Arc<crate::delivery::engine::registry::RuleRegistry>,
    /// Handlers for the engine's custom action kinds (`with_action_handlers`; none by
    /// default).
    pub action_handlers: Arc<crate::delivery::engine::registry::ActionHandlers>,
    /// Extensions that attach an embedder's facts to each PR snapshot the engine observes
    /// (`with_observer_extensions`; none by default).
    pub observer_extensions: crate::delivery::engine::extend::ObserverExtensions,
    /// An embedder's MCP tools, served on `/mcp` after the core's
    /// (`embed::ServerBuilder::with_mcp_tools`; none by default).
    pub(crate) mcp_tools: Arc<crate::embed::tools::ExtTools>,
    /// Approved `mcp-tool` extensions, proxied on `/mcp` (`service::mcp_proxy`).
    pub mcp_proxy: Arc<crate::service::mcp_proxy::McpProxy>,
    /// What this process knows about the scope's delivery engine (start, last reconcile,
    /// budget use), attached by `Engine::from_state`; detached when the engine does
    /// not run here. In memory, per state: `with_scope_id` gives a state its own.
    pub engine: crate::delivery::engine::status::EngineRuntime,
    /// This state's scope, when the embedder says (`with_scope_id`); the install callback
    /// compares a signed state with it when there is no `forge_scopes`.
    pub scope_id: Option<crate::domain::ScopeId>,
    /// Web UI sessions and login limits.
    pub ui: Arc<UiState>,
    /// Whether a signed-in UI session is the instance admin, who sees server-wide pages
    /// (`/ui/admin/health`). True for `axl serve`: whoever can sign in to its UI is the
    /// server's owner (the same rule that lets them approve an owner grant at
    /// `/ui/move-grant`). An embedder whose UI serves tenants of a shared process turns it
    /// off with [`AppState::without_instance_admin`], and those pages answer 404.
    pub instance_admin: bool,
    /// This scope's GitHub credentials (see `with_github`); `None` turns the GitHub source
    /// off.
    pub github: Option<crate::delivery::github::credentials::GithubProviders>,
    /// This scope's GitHub credential resolver (App, stored token, env token per repo);
    /// `None` when no GitHub credential can exist (no env token, no env App, no
    /// `AXL_SECRET_KEY`).
    pub credentials: Option<Arc<crate::delivery::github::resolver::CredentialResolver>>,
    /// The last poll's update PRs of config-file sources that follow a ref
    /// (`service::sources::bumps`).
    pub source_bumps: Arc<crate::service::sources::bumps::BumpBoard>,
    /// The delivery engine's handle (Recheck now, link candidates, token expiry); `None`
    /// without a GitHub credential.
    pub engine_handle: Option<crate::delivery::engine::handle::EngineHandle>,
    /// GitHub client for review-thread operations: always uses the read credential for
    /// ownership/link checks, and uses a write credential for mutations when configured.
    pub review_client: Option<Arc<crate::delivery::github::client::GithubClient>>,
    /// The client the task page's **Merge PR** uses: set only with both a read provider (it
    /// reads the PR again first) and a merge provider (`AXL_GITHUB_TOKEN` and
    /// `AXL_GITHUB_MERGE_TOKEN` in the binary).
    pub merger: Option<Arc<crate::delivery::github::client::GithubClient>>,
    /// Owner grants for the `axl move` admin routes (in memory, like UI sessions).
    pub admin_grants: Arc<admin::AdminGrants>,
    /// One `GET /v1/admin/backup` at a time: its single permit is held until the download
    /// ends.
    pub backup_lock: Arc<tokio::sync::Semaphore>,
    /// Receiver leases for `axl watch`, stored on the session row.
    pub receivers: Arc<dyn crate::service::receiver::ReceiverLeases>,
    /// The lease for background work and scrape-time stored-state gauges.
    pub leader: Arc<LeaderLease>,
    /// The intervals the lease and the UI pulse wait on (`with_timing`; production values
    /// by default).
    pub timing: Timing,
    /// Prometheus metrics, served by `metrics_router` on `AXL_METRICS_BIND`.
    pub metrics: Arc<crate::metrics::Metrics>,
    /// When a request's session touch and lease renewal are due (shared with `tasks`).
    pub throttle: Arc<SessionThrottle>,
    /// What the last check of the GitHub App's settings found (`service::github_app_sync`):
    /// the Needs you card and the Health tab's line read it. In memory, per replica.
    pub app_drift: Arc<crate::service::github_app_sync::AppDriftState>,
    /// The lifecycle policy every service decides through (`with_lifecycle_policy`; the
    /// built-in policy by default).
    pub lifecycle: Arc<crate::service::lifecycle::Lifecycle>,
    /// The skills read from each source commit (`service::skills`), in memory per replica.
    pub skills: Arc<crate::service::skills::SkillCache>,
}

/// Intervals the server waits on. Production runs [`Timing::default`]; tests shorten them
/// with [`AppState::with_timing`] to keep their waits short, with the same orderings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    pub lease: crate::service::leader::LeaseTiming,
    /// See [`crate::ui::transport::PULSE_MIN_GAP`].
    pub pulse_min_gap: std::time::Duration,
    /// See [`crate::ui::transport::PULSE_WARM_FOR`]; zero keeps the shared top-bar counts
    /// current only while a `/ui/live` tab is open.
    pub pulse_warm_for: std::time::Duration,
    /// See [`crate::http::forge::WEBHOOK_RENEW_EVERY`].
    pub webhook_renew_every: std::time::Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            lease: crate::service::leader::LeaseTiming::PRODUCTION,
            pulse_min_gap: crate::ui::transport::PULSE_MIN_GAP,
            pulse_warm_for: crate::ui::transport::PULSE_WARM_FOR,
            webhook_renew_every: crate::http::forge::WEBHOOK_RENEW_EVERY,
        }
    }
}

/// A one-way "the server is stopping" flag that any number of tasks can wait on.
#[derive(Clone)]
pub struct Shutdown(Arc<watch::Sender<bool>>);

impl Shutdown {
    pub fn new() -> Self {
        Self(Arc::new(watch::channel(false).0))
    }

    pub fn trigger(&self) {
        self.0.send_replace(true);
    }

    pub(crate) fn is_triggered(&self) -> bool {
        *self.0.borrow()
    }

    /// Resolves once `trigger` has been called (immediately if it already was).
    pub async fn wait(&self) {
        let mut rx = self.0.subscribe();
        let _ = rx.wait_for(|stopping| *stopping).await;
    }
}

impl Default for Shutdown {
    fn default() -> Self {
        Self::new()
    }
}

/// How long `serve` waits for in-flight requests after shutdown starts before returning.
pub const SHUTDOWN_DRAIN: Duration = Duration::from_secs(5);

/// Serves `router(state)` on `listener` until `signal` resolves. Then it fires
/// `state.shutdown` (ending SSE streams), stops accepting connections, and waits at most
/// `SHUTDOWN_DRAIN` for in-flight requests before returning anyway.
pub async fn serve(
    listener: tokio::net::TcpListener,
    state: AppState,
    signal: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let shutdown = state.shutdown.clone();
    serve_router(listener, router(state), shutdown, signal).await
}

/// `serve` for an already composed `app` (`embed::Server` adds its extension routes):
/// fires `shutdown` when `signal` resolves, then drains for at most `SHUTDOWN_DRAIN`.
pub(crate) async fn serve_router(
    listener: tokio::net::TcpListener,
    app: Router,
    shutdown: Shutdown,
    signal: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let trigger = shutdown.clone();
    let app = app.into_make_service_with_connect_info::<std::net::SocketAddr>();
    let server = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            signal.await;
            trigger.trigger();
        })
        .into_future();
    tokio::select! {
        result = server => result,
        () = async {
            shutdown.wait().await;
            tokio::time::sleep(SHUTDOWN_DRAIN).await;
        } => {
            eprintln!(
                "axl: in-flight requests still open after {}s, exiting anyway",
                SHUTDOWN_DRAIN.as_secs()
            );
            Ok(())
        }
    }
}

/// Serves `metrics_router(state)` on `listener` until `state.shutdown` fires (which
/// `serve` does when its signal resolves), so both listeners stop together.
pub async fn serve_metrics(
    listener: tokio::net::TcpListener,
    state: AppState,
) -> std::io::Result<()> {
    let shutdown = state.shutdown.clone();
    axum::serve(listener, metrics_router(state))
        .with_graceful_shutdown(async move { shutdown.wait().await })
        .await
}

/// The metrics listener's whole router: `GET /metrics` (OpenMetrics text), nothing else, no
/// auth. It is meant for a separate port that only the cluster's scraper reaches, never
/// for the public ingress.
pub fn metrics_router(state: AppState) -> Router {
    Router::new()
        .route("/metrics", get(metrics))
        .with_state(state)
}

async fn metrics(State(state): State<AppState>) -> Response {
    let own = state
        .metrics
        .scrape_replica(
            &*state.store,
            state.clock.now(),
            state.config.presence_stale,
            &state.leader,
        )
        .await;
    // A supervised web child merges its worker's series (unless the worker has its own
    // listener), each sample labelled with its role.
    let body = match supervised_worker(&state) {
        // No address yet: the web series still carry `role="web"`.
        Some(worker) if state.config.worker_metrics_bind.is_none() => {
            let theirs = match worker {
                Some(worker) => ask_worker(worker, "/metrics", None)
                    .await
                    .unwrap_or_default(),
                None => String::new(),
            };
            crate::supervise::metrics::merge(&own, &theirs)
        }
        _ => own,
    };
    ([(header::CONTENT_TYPE, crate::metrics::CONTENT_TYPE)], body).into_response()
}

/// In a supervised web child, `Some`: the worker child's address as the supervisor last
/// told it (the same family's loopback for an unspecified address), or `None` while the worker has not
/// reported one (starting, or failing to bind). `None` for every other process.
fn supervised_worker(state: &AppState) -> Option<Option<std::net::SocketAddr>> {
    if state.config.role != ServerRole::Web || !state.config.supervised {
        return None;
    }
    Some(crate::supervise::supervised_worker_addr().map(crate::supervise::reachable))
}

/// `GET http://<worker><path>`'s body within a second (two for metrics); `None` when the
/// worker does not answer in time (or, for metrics, answers other than 2xx).
async fn ask_worker(
    worker: std::net::SocketAddr,
    path: &str,
    accept: Option<&str>,
) -> Option<String> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(if accept.is_some() { 1 } else { 2 }))
        .build()
        .ok()?;
    let mut req = client.get(format!("http://{worker}{path}"));
    if let Some(accept) = accept {
        req = req.header(header::ACCEPT, accept);
    }
    let res = req.send().await.ok()?;
    // A 503 readiness still says why in its JSON; a failed scrape says nothing.
    if !res.status().is_success() && accept.is_none() {
        return None;
    }
    res.text().await.ok()
}

impl AppState {
    /// What the Needs you card builders (`service::needs`) read of this state.
    pub fn needs_ctx(&self) -> crate::service::needs::Ctx<'_> {
        crate::service::needs::Ctx {
            store: &*self.store,
            clock: &*self.clock,
            config: &self.config,
            delivery: &self.delivery,
            merger: &self.merger,
            app_drift: &self.app_drift,
            instance_admin: self.instance_admin,
            handoff: &self.handoff,
            autonomy: &self.autonomy,
        }
    }

    /// `ChatService` over this state's store, messages and bus (Chat, classic and React).
    pub fn chat(&self) -> crate::service::chat::ChatService {
        crate::service::chat::ChatService::new(
            self.store.clone(),
            self.clock.clone(),
            self.messages.clone(),
            self.bus.clone(),
            self.config.presence_stale,
        )
    }

    /// Writes the forge webhook health this state buffered, then that of every scope its
    /// webhook fanned a delivery out to. A failed write is logged and kept for the next one.
    pub async fn flush_webhook_health(&self) {
        if let Err(e) = self.webhook_health.flush(&*self.store).await {
            eprintln!("axl: webhook health: {e}");
        }
        let targets = self
            .forge_health_targets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for (buffer, store) in targets {
            if let Err(e) = buffer.flush(&*store).await {
                eprintln!("axl: webhook health: {e}");
            }
        }
    }

    /// Builds the services over `store`, with message and task changes published on one bus.
    /// Every call to `store` is timed into `axl_store_query_seconds` (whether or not a
    /// metrics listener is configured: the cost is a clock read and an atomic add).
    pub fn new(store: Arc<dyn Store>, clock: Arc<dyn Clock>, config: ServerConfig) -> Self {
        let metrics = Arc::new(crate::metrics::Metrics::with_clock(clock.clone()));
        let cache = Arc::new(crate::store::cache::StoreCache::new(clock.clone()));
        let store: Arc<dyn Store> = Arc::new(
            crate::store::metered::MeteredStore::new(store, metrics.clone())
                .with_cache(cache.clone()),
        );
        let bus = EventBus::with_metrics(store.clone(), clock.clone(), metrics.clone());
        let lifecycle = Arc::new(crate::service::lifecycle::Lifecycle::builtin());
        let wake = Arc::new(
            WakeService::new(store.clone(), clock.clone(), &config)
                .with_events(bus.clone())
                .with_metrics(metrics.clone()),
        );
        let handoff = Arc::new(
            crate::service::handoff::HandoffService::new(
                store.clone(),
                clock.clone(),
                wake.clone(),
                &config,
            )
            .with_events(bus.clone())
            .with_metrics(metrics.clone())
            .with_lifecycle(lifecycle.clone()),
        );
        // Postgres mode writes heartbeat presence every half `presence_stale` (every other
        // beat of a bridge), since each store call there costs a transaction.
        let throttle = SessionThrottle::new(clock.clone());
        let throttle = Arc::new(if config.trims_heartbeats() {
            throttle.with_heartbeat_every(config.presence_stale / 2)
        } else {
            throttle
        });
        let tasks = Arc::new(
            TaskService::from_config(store.clone(), clock.clone(), &config)
                .with_events(bus.clone())
                .with_wake(wake.clone())
                .with_throttle(throttle.clone())
                .with_lifecycle(lifecycle.clone()),
        );
        let delivery = Arc::new(
            DeliveryService::from_config(store.clone(), clock.clone(), &config)
                .with_events(bus.clone())
                .with_wake(wake.clone())
                .with_throttle(throttle.clone())
                .with_lifecycle(lifecycle.clone()),
        );
        let autonomy = Arc::new(
            crate::service::autonomy::AutonomyService::new(store.clone(), clock.clone(), &config)
                .with_events(bus.clone())
                .with_wake(wake.clone())
                .with_tasks(tasks.clone())
                .with_delivery(delivery.clone())
                .with_metrics(metrics.clone())
                .with_lifecycle(lifecycle.clone()),
        );
        let (credentials, github) = credentials_from_config(&config, &store, &clock, &metrics);
        crate::ui::prepare_realm_key(&config);
        let state = Self {
            auth: Arc::new(AuthService::new(store.clone(), clock.clone())),
            messages: Arc::new(
                MessageService::new(store.clone(), clock.clone())
                    .with_events(bus.clone())
                    .with_wake(wake.clone()),
            ),
            tasks,
            autonomy,
            delivery,
            enroll: Arc::new(EnrollService::new(
                store.clone(),
                clock.clone(),
                bus.clone(),
            )),
            hosts: Arc::new(crate::service::hosts::HostService::new(
                store.clone(),
                clock.clone(),
            )),
            wake,
            handoff,
            usage: Arc::new(UsageService::new(
                store.clone(),
                clock.clone(),
                Arc::new(PriceTable::builtin()),
            )),
            bus,
            shutdown: Shutdown::new(),
            rate_limit: Arc::new(RateLimiter::new(
                config.rate_limit_per_sec,
                config.rate_limit_burst,
            )),
            enroll_limit: Arc::new(SharedLimiter::per_minute(
                "enroll",
                enroll::ENROLL_PER_MINUTE,
            )),
            hook_limit: Arc::new(SharedLimiter::per_minute(
                "delivery_hook",
                delivery::HOOK_PER_MINUTE,
            )),
            forge_hook_limit: Arc::new(RateLimiter::per_minute(forge::FORGE_HOOK_PER_MINUTE)),
            webhook_health: Arc::default(),
            forge_health_targets: Arc::default(),
            webhook_wake: Arc::default(),
            forge_scopes: None,
            engine_rules: Arc::new(crate::delivery::engine::registry::RuleRegistry::builtin()),
            action_handlers: Arc::new(crate::delivery::engine::registry::ActionHandlers::new()),
            observer_extensions: Vec::new(),
            mcp_tools: Arc::default(),
            mcp_proxy: Arc::new(crate::service::mcp_proxy::McpProxy::new(
                store.clone(),
                clock.clone(),
            )),
            engine: crate::delivery::engine::status::EngineRuntime::default(),
            scope_id: None,
            instance_admin: true,
            ui: Arc::new(UiState::new(crate::ui::cookie_name(
                config.bind,
                config.public_url.as_deref(),
            ))),
            github: None,
            credentials,
            source_bumps: Arc::default(),
            engine_handle: None,
            review_client: None,
            merger: None,
            admin_grants: Arc::new(admin::AdminGrants::new(store.clone())),
            backup_lock: Arc::new(tokio::sync::Semaphore::new(1)),
            receivers: Arc::new(crate::service::receiver::StoreLeases::new(store.clone())),
            metrics,
            leader: Arc::new(LeaderLease::new(
                &config,
                store.clone(),
                clock.clone(),
                Timing::default().lease,
            )),
            timing: Timing::default(),
            throttle,
            app_drift: Arc::new(crate::service::github_app_sync::AppDriftState::new()),
            lifecycle,
            skills: Arc::default(),
            config: Arc::new(config),
            store,
            cache,
            clock,
        };
        match github {
            Some((read, merge)) => state.with_github(read, merge),
            None => state,
        }
    }

    /// The skills a session in `project` is served (`service::skills`); a source commit not
    /// read yet is read from GitHub with the scope's read credential.
    pub async fn session_skills(
        &self,
        project: Option<&crate::domain::Project>,
    ) -> Result<crate::service::skills::SessionSkills, crate::store::StoreError> {
        crate::service::skills::for_project(
            &*self.store,
            &self.skills,
            || Arc::new(registry_admin::read_forge(self)),
            project,
        )
        .await
    }

    /// Records that `session` made a tool call (or hook activity) now: `touch_tool_call`,
    /// at most every `throttle::TOUCH_EVERY` per session (the first in this process always
    /// writes), then the lease renewal if it is due (`TaskService::renew_if_due`).
    pub async fn record_activity(&self, session: SessionId) -> Result<(), TaskError> {
        if self.throttle.tool_call_due(session)
            && let Err(e) = self.store.touch_tool_call(session, self.clock.now()).await
        {
            self.throttle.touch_failed(session);
            return Err(e.into());
        }
        self.tasks.renew_if_due(session, false).await?;
        Ok(())
    }

    /// Records a heartbeat of `session` now: `touch_heartbeat`, at most every
    /// `throttle::TOUCH_EVERY` per session (half `presence_stale` in Postgres mode; a
    /// tool-call touch counts), then the lease renewal if it is due.
    pub async fn record_heartbeat(
        &self,
        session: SessionId,
        workspace_live: bool,
    ) -> Result<(), TaskError> {
        if self.throttle.heartbeat_due(session)
            && let Err(e) = self.store.touch_heartbeat(session, self.clock.now()).await
        {
            self.throttle.touch_failed(session);
            return Err(e.into());
        }
        self.tasks.renew_if_due(session, workspace_live).await?;
        Ok(())
    }

    /// Turns the GitHub source on from stored credentials: when `github` is `None` and a
    /// stored App or token exists, installs the resolver; when `merger` is `None` and a
    /// stored App or merge token exists, adds the merge provider. Reads the store once. Call
    /// it before starting the engine (it replaces the engine handle when it installs).
    pub async fn adopt_stored_credentials(self) -> Self {
        use crate::delivery::github::credentials::GithubCredentials;
        let Some(resolver) = self.credentials.clone() else {
            return self;
        };
        let as_creds = || resolver.clone() as Arc<dyn GithubCredentials>;
        match &self.github {
            None if resolver.has_any_source().await => {
                let merge = resolver.may_merge().await.then(as_creds);
                self.with_github(as_creds(), merge)
            }
            Some(g) if g.merge.is_none() && resolver.may_merge().await => {
                let read = g.read.clone();
                self.with_github(read, Some(as_creds()))
            }
            _ => self,
        }
    }

    /// Replaces the GitHub credentials of this scope's state: sets `github`, a fresh
    /// `engine_handle`, and `merger` (a client over `ByPurpose`) when `merge` is given, else `None`.
    /// Call it before starting the engine (`Engine::from_state`). `AppState::new` calls it
    /// with `AXL_GITHUB_TOKEN` (and `AXL_GITHUB_MERGE_TOKEN`) when the token is set.
    pub fn with_github(
        mut self,
        read: Arc<dyn crate::delivery::github::credentials::GithubCredentials>,
        merge: Option<Arc<dyn crate::delivery::github::credentials::GithubCredentials>>,
    ) -> Self {
        use crate::delivery::github::credentials::{ByPurpose, GithubProviders};
        let providers = GithubProviders { read, merge };
        let client = Arc::new(
            crate::delivery::github::client::GithubClient::new(
                self.config.github.api_url.clone(),
                Arc::new(ByPurpose(providers.clone())),
                self.store.clone(),
                self.clock.clone(),
            )
            .with_metrics(self.metrics.clone()),
        );
        self.review_client = Some(client.clone());
        self.merger = providers.merge.is_some().then_some(client);
        let engine_handle = crate::delivery::engine::handle::EngineHandle::new();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let mut events = self.bus.subscribe();
            let candidates = engine_handle.clone();
            runtime.spawn(async move {
                loop {
                    match events.recv().await {
                        Ok(crate::events::Event::EngineCandidates {
                            repo,
                            candidates: found,
                            ..
                        }) => {
                            if let Some(repo) = crate::delivery::links::RepoRef::parse(&repo) {
                                candidates.set_candidates(&repo, found);
                            }
                        }
                        Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                    }
                }
            });
        }
        self.engine_handle = Some(engine_handle);
        self.bus
            .enable_engine_nudges(crate::delivery::engine::github::github_host(
                &self.config.github.api_url,
            ));
        self.github = Some(providers);
        self
    }

    /// Fills `source_bumps` from GitHub on a replica that does not poll them (see
    /// `service::sources::bumps::look_up`); a no-op without a GitHub credential.
    pub async fn look_up_source_bumps(&self) {
        let Some(resolver) = self.credentials.as_deref() else {
            return;
        };
        let mint =
            |repo: crate::delivery::links::RepoRef| -> futures_util::future::BoxFuture<'_, _> {
                Box::pin(async move {
                    resolver
                        .mint_config_pr_token(&repo)
                        .await
                        .map(|t| t.map(|t| t.token))
                })
            };
        crate::service::sources::bumps::look_up(
            &*self.store,
            resolver.app_client(),
            &mint,
            &self.source_bumps,
        )
        .await;
    }

    /// Runs the scheduled background work for as long as this replica holds the lease.
    pub fn spawn_leader_tasks(&self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(self.leader_tasks())
    }

    /// The future `spawn_leader_tasks` spawns: the leader campaign and, while this replica
    /// holds the lease, the scheduled background work. Says on the log at once whether the
    /// delivery engine runs. `embed::Server::start` runs it as a server-owned task.
    pub fn leader_tasks(&self) -> impl Future<Output = ()> + Send + 'static {
        use crate::delivery::engine::runner::Engine;

        let state = self.clone();
        let run_remote_feeds = state.config.role != ServerRole::Web;
        let run_engine = run_remote_feeds && state.github.is_some();
        for name in &state.config.retired_env {
            eprintln!(
                "axl: warning: {name} is set but no longer read: the delivery engine runs whenever \
                 a GitHub credential is configured (see docs/delivery.md)"
            );
        }
        if state.config.role == ServerRole::Web {
            eprintln!("axl: delivery engine: off (role web)");
        } else if run_engine {
            let fallback = state.config.engine_reconcile.min(state.config.github.poll);
            eprintln!(
                "axl: delivery engine: on, {} (reconcile every {}s while webhooks are healthy, else every {}s)",
                state.config.github.api_url,
                state.config.engine_reconcile.as_secs(),
                fallback.as_secs()
            );
        } else {
            eprintln!(
                "axl: delivery engine: off (no GitHub credential; remote feeds remain enabled)"
            );
        }
        async move {
            let work_state = state.clone();
            let shutdown = state.shutdown.clone();
            state
                .leader
                .run(shutdown, move || {
                    let state = work_state.clone();
                    // Boxed, with the engine boxed inside: the joined loops are tens of KiB,
                    // and the leader's `select!` and session loop would otherwise move them
                    // across the stack of whichever thread polls them (a 2 MiB test thread
                    // overflowed).
                    Box::pin(async move {
                        // The term signal stops both tickers and the engine's detached prune loop
                        // when PostgreSQL drops this replica's advisory-lock session.
                        let term = state.leader.current().unwrap_or_default();
                        let remote_feeds = Arc::new(
                            crate::service::task_sources::remote_feed::RemoteFeedSource::new(
                                state.store.clone(),
                                Arc::new(crate::service::task_sources::TaskSourceService::new(
                                    state.store.clone(),
                                    state.tasks.clone(),
                                )),
                                state.clock.clone(),
                            ),
                        );
                        let engine_state = state.clone();
                        let remote_period = state.config.engine_reconcile;
                        let engine_term = term.clone();
                        let remote_term = term.clone();
                        // Reconcile built-in sources independently of the leader loops. GitHub
                        // reads can be slow, and source fetches already use bounded concurrency.
                        let bootstrap_state = state.clone();
                        let bootstrap_term = term.clone();
                        tokio::spawn(async move {
                            let Some(github) = bootstrap_state.github.as_ref() else {
                                return;
                            };
                            let forge = crate::delivery::engine::github::GithubForge::new(
                                bootstrap_state.config.github.api_url.clone(),
                                github.read.clone(),
                                bootstrap_state.clock.clone(),
                                crate::delivery::engine::github::GithubForgeOptions {
                                    concurrency: 2,
                                    budget_percent: Some(
                                        crate::settings::DEFAULT_GITHUB_BUDGET_PERCENT,
                                    ),
                                },
                            );
                            // Built-in bootstrap with retries.
                            let bootstrap = async {
                                let mut retry_delay = Duration::from_secs(30);
                                loop {
                                    let result = tokio::select! {
                                        _ = bootstrap_term.wait() => return,
                                        result = crate::service::sources::bootstrap_builtin_sources(
                                            &*bootstrap_state.store,
                                            forge.transport(),
                                            bootstrap_state.clock.now(),
                                        ) => result,
                                    };
                                    match result {
                                        Ok(()) => break,
                                        Err(error) => {
                                            eprintln!("axl: built-in source refresh: {error}");
                                        }
                                    }
                                    tokio::select! {
                                        _ = bootstrap_term.wait() => return,
                                        _ = tokio::time::sleep(retry_delay) => {}
                                    }
                                    retry_delay = retry_delay
                                        .saturating_mul(2)
                                        .min(Duration::from_secs(15 * 60));
                                }
                            };
                            // Every source hourly on the same transport (its ETags make an
                            // unmoved ref a free 304), whether or not the bootstrap succeeded.
                            let poll = async {
                                loop {
                                    tokio::select! {
                                        _ = bootstrap_term.wait() => return,
                                        _ = tokio::time::sleep(crate::service::sources::updates::POLL_INTERVAL) => {}
                                    }
                                    // A changed `registry.official` or
                                    // `registry.official_repo` lands within the hour.
                                    let reconcile = tokio::select! {
                                        _ = bootstrap_term.wait() => return,
                                        result = crate::service::sources::bootstrap_builtin_sources(
                                            &*bootstrap_state.store,
                                            forge.transport(),
                                            bootstrap_state.clock.now(),
                                        ) => result,
                                    };
                                    if let Err(error) = reconcile {
                                        eprintln!("axl: official marketplace: {error}");
                                    }
                                    tokio::select! {
                                        _ = bootstrap_term.wait() => return,
                                        _ = crate::service::sources::updates::poll_sources(
                                            &*bootstrap_state.store,
                                            forge.transport(),
                                            bootstrap_state.clock.now(),
                                        ) => {}
                                    }
                                }
                            };
                            // Config-file sources that follow a ref: an update PR in the
                            // file's repo, at once and then on the source poll's cadence.
                            let bumps = async {
                                let resolver = bootstrap_state.credentials.as_deref();
                                // Without a resolver nothing can write: every bump is a warning.
                                let anonymous = crate::delivery::github::app::AppClient::new(
                                    bootstrap_state.config.github.api_url.clone(),
                                );
                                let client = resolver.map_or(&anonymous, |r| r.app_client());
                                let mint = |repo: crate::delivery::links::RepoRef| -> futures_util::future::BoxFuture<'_, _> {
                                    Box::pin(async move {
                                        match resolver {
                                            Some(r) => r.mint_config_pr_token(&repo).await.map(|t| t.map(|t| t.token)),
                                            None => Ok(None),
                                        }
                                    })
                                };
                                loop {
                                    tokio::select! {
                                        _ = bootstrap_term.wait() => return,
                                        _ = crate::service::sources::bumps::poll_bumps(
                                            &*bootstrap_state.store,
                                            forge.transport(),
                                            client,
                                            &mint,
                                            &bootstrap_state.source_bumps,
                                        ) => {}
                                    }
                                    tokio::select! {
                                        _ = bootstrap_term.wait() => return,
                                        _ = tokio::time::sleep(crate::service::sources::updates::POLL_INTERVAL) => {}
                                    }
                                }
                            };
                            tokio::join!(bootstrap, poll, bumps);
                        });
                        // Each loop is boxed: inline, the join holds all their futures at
                        // once and polling it overflowed a debug build's 2 MiB test stack.
                        tokio::join!(
                            Box::pin(state.wake.clone().run_ticker(term.clone())),
                            Box::pin(state.wake.clone().run_pruner(term.clone())),
                            Box::pin(state.handoff.clone().run_ticker(term.clone())),
                            Box::pin(state.autonomy.clone().run_ticker(term.clone())),
                            Box::pin(state.tasks.clone().run_plan_auto_ticker(term.clone())),
                            Box::pin(
                                state
                                    .autonomy
                                    .clone()
                                    .run_publisher(state.bus.clone(), term.clone())
                            ),
                            Box::pin(
                                state
                                    .delivery
                                    .clone()
                                    .run_pending_merge_checks(state.merger.clone(), term.clone())
                            ),
                            Box::pin(
                                state
                                    .delivery
                                    .clone()
                                    .run_release_settings_sync(state.bus.clone(), term.clone())
                            ),
                            Box::pin(
                                Arc::new(crate::service::schedules::ScheduleService::new(
                                    state.store.clone(),
                                    state.clock.clone(),
                                    state.tasks.clone(),
                                ))
                                .run_ticker(term.clone())
                            ),
                            Box::pin(crate::service::stats::run_reconciler(
                                state.store.clone(),
                                state.clock.clone(),
                                term.clone(),
                            )),
                            {
                                // The hourly installation and repository refresh (startup
                                // runs the first one on every replica).
                                let refresh = state.credentials.clone().map(|resolver| {
                                    Arc::new(
                                        crate::service::forge_credentials::ForgeCredentialService::new(
                                            state.store.clone(),
                                            state.clock.clone(),
                                            resolver,
                                        ),
                                    )
                                });
                                let term = term.clone();
                                let bus = state.bus.clone();
                                Box::pin(async move {
                                    if let Some(service) = refresh {
                                        service.run_refresh(term, bus).await;
                                    }
                                })
                            },
                            Box::pin(async move {
                                if run_engine && let Some(engine) = Engine::from_state(&engine_state) {
                                    Box::pin(Arc::new(engine).run(engine_term)).await;
                                }
                            }),
                            Box::pin(async move {
                                if run_remote_feeds {
                                    remote_feeds
                                        .run_ticker(remote_term, remote_period)
                                        .await;
                                }
                            }),
                        );
                    })
                })
                .await;
        }
    }

    /// One pass of every per-scope loop `axl serve` runs on a timer: wake, handoff,
    /// autonomy, the pending merge check, recurring tasks, due automatic plan approvals and
    /// the delivery settings sync (`service::delivery::release_settings`), in that order.
    /// Every loop runs even when an earlier one fails; the first error is returned. For an embedder that drives a scope's loops itself instead of
    /// spawning their tickers: call it at `WakeService::next_due`, and at least every
    /// `service::wake::TICK`. The handoff bus subscriber (`HandoffService::spawn_subscriber`)
    /// and the settings cache's (`service::settings::spawn_cache_subscriber`) are
    /// event-driven, not timers, so they are not part of this.
    pub async fn tick_once(&self) -> Result<(), crate::store::StoreError> {
        let wake = self.wake.tick().await;
        let handoff = self.handoff.tick().await;
        let autonomy = self.autonomy.tick().await.map(|_| ());
        let merges = self
            .delivery
            .check_pending_merges(self.merger.as_deref())
            .await;
        let schedules = crate::service::schedules::ScheduleService::new(
            self.store.clone(),
            self.clock.clone(),
            self.tasks.clone(),
        )
        .tick()
        .await
        .map(|_| ());
        let plans = self.tasks.tick_plan_auto().await.map(|_| ());
        let release = self.delivery.sync_release_settings().await.map(|_| ());
        wake.and(handoff)
            .and(autonomy)
            .and(merges)
            .and(schedules)
            .and(plans)
            .and(release)
    }

    /// The owner's "Move tasks and history to it" (see `IdentityService::adopt`). A merge
    /// publishes `ProjectMerged`, so open event streams of the merged project's sessions
    /// pick up their surviving agent and project ids.
    pub async fn adopt_project(
        &self,
        id: crate::domain::ProjectId,
    ) -> Result<crate::domain::Adoption, crate::store::StoreError> {
        let out = crate::service::identity::IdentityService::adopt(&*self.store, &*self.clock, id)
            .await?;
        if let crate::domain::Adoption::Merged(into) = &out {
            self.merged(id, into).await;
        }
        Ok(out)
    }

    /// The owner's "Move into another project…" (see `IdentityService::move_into`): merges
    /// local project `id` into `target`, then publishes `ProjectMerged` like an adoption's
    /// merge. Returns the target.
    pub async fn move_project(
        &self,
        id: crate::domain::ProjectId,
        target: crate::domain::ProjectId,
    ) -> Result<crate::domain::Project, crate::store::StoreError> {
        let into = crate::service::identity::IdentityService::move_into(
            &*self.store,
            &*self.clock,
            id,
            target,
        )
        .await?;
        self.merged(id, &into).await;
        Ok(into)
    }

    /// After project `from` merged into `into`: open event streams of `from`'s sessions
    /// pick up their surviving agent and project ids, and `into`'s shipping tasks are
    /// recomputed against its stages.
    async fn merged(&self, from: crate::domain::ProjectId, into: &crate::domain::Project) {
        self.bus
            .emit(crate::events::Event::ProjectMerged {
                from,
                into: into.id,
            })
            .await;
        // The merge committed; a failed recompute is logged, and the next stage save,
        // advance or Mark done settles those tasks.
        if let Err(e) = self.delivery.refold(into).await {
            eprintln!("axl: failed to recompute delivery after merging {from}: {e}");
        }
    }

    /// Hands forge deliveries and install callbacks to the scopes `scopes` names (a server
    /// that serves several scopes from one process).
    pub fn with_forge_scopes(mut self, scopes: Arc<dyn forge::ForgeScopes>) -> Self {
        self.forge_scopes = Some(scopes);
        self
    }

    /// Runs `rules` in the delivery engine instead of the built-in set (an embedder starts
    /// from `RuleRegistry::builtin()` and registers its own).
    pub fn with_engine_rules(
        mut self,
        rules: crate::delivery::engine::registry::RuleRegistry,
    ) -> Self {
        self.engine_rules = Arc::new(rules);
        self
    }

    /// Performs the engine's custom action kinds with `handlers`.
    pub fn with_action_handlers(
        mut self,
        handlers: crate::delivery::engine::registry::ActionHandlers,
    ) -> Self {
        self.action_handlers = Arc::new(handlers);
        self
    }

    /// Runs `extensions` on every PR snapshot the delivery engine observes, before it is
    /// stored (their facts land in `PrSnapshot::extra`).
    pub fn with_observer_extensions(
        mut self,
        extensions: crate::delivery::engine::extend::ObserverExtensions,
    ) -> Self {
        self.observer_extensions = extensions;
        self
    }

    /// Serves `tools` on `/mcp` after the core tools (already validated by the builder).
    pub(crate) fn with_mcp_tools(mut self, tools: crate::embed::tools::ExtTools) -> Self {
        self.mcp_tools = Arc::new(tools);
        self
    }

    /// Records which scope this state serves. The state gets its own, detached engine
    /// runtime, so a state cloned from another scope's never shows that scope's engine; call
    /// it before `Engine::from_state`.
    pub fn with_scope_id(mut self, scope: crate::domain::ScopeId) -> Self {
        self.scope_id = Some(scope);
        self.engine = crate::delivery::engine::status::EngineRuntime::detached();
        self.lifecycle.set_scope(Some(scope));
        self
    }

    /// Makes every lifecycle decision of this state's services through `policy` (see
    /// `service::lifecycle`); the built-in policy by default.
    pub fn with_lifecycle_policy(
        self,
        policy: Arc<dyn crate::service::lifecycle::LifecyclePolicy>,
    ) -> Self {
        self.lifecycle.set_policy(policy);
        self
    }

    /// Takes the fleet's tier limits from `policy` (autonomy's queue and node claims).
    pub fn with_fleet_policy(
        self,
        policy: Arc<dyn crate::service::lifecycle::FleetPolicy>,
    ) -> Self {
        self.lifecycle.set_fleet_policy(policy);
        self
    }

    /// Takes the instance admin's pages away from this state's UI sessions (see
    /// [`AppState::instance_admin`]): for an embedder whose UI users are tenants.
    pub fn without_instance_admin(mut self) -> Self {
        self.instance_admin = false;
        self
    }

    /// Waits `timing` instead of the production intervals (tests). Call it before the leader
    /// tasks or a `/ui/live` stream start: it replaces the lease.
    pub fn with_timing(mut self, timing: Timing) -> Self {
        self.timing = timing;
        self.leader = Arc::new(LeaderLease::new(
            &self.config,
            self.store.clone(),
            self.clock.clone(),
            timing.lease,
        ));
        self
    }

    /// Uses `prices` instead of the built-in table.
    pub fn with_prices(mut self, prices: PriceTable) -> Self {
        self.usage = Arc::new(UsageService::new(
            self.store.clone(),
            self.clock.clone(),
            Arc::new(prices),
        ));
        self
    }
}

/// The authenticated caller's token, set by `require_token`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthToken(pub TokenId);

/// The authenticated caller's token kind, set by `require_token` beside `AuthToken`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthKind(pub crate::domain::TokenKind);

/// The full server: unauthenticated probes, the token-protected `/v1` API and MCP endpoint
/// (`/mcp`, Streamable HTTP), and the cookie-session web UI under `/ui`. Must be called
/// inside a Tokio runtime.
pub fn router(state: AppState) -> Router {
    router_with(state, Router::new())
}

/// `router` with `extensions` (an embedder's routes, already behind their auth layer)
/// merged in under the server's outer layers: version headers, request timing and
/// compression wrap them as they wrap the core routes. A worker (`AXL_ROLE=worker`) mounts
/// only the probes, so no extension route either.
pub(crate) fn router_with(state: AppState, extensions: Router) -> Router {
    let probes = Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz));
    if state.config.role == ServerRole::Worker {
        // A supervised worker without its own metrics listener serves `/metrics` here, on
        // its loopback probe port, for the web child to merge into its own.
        let probes = if state.config.supervised && state.config.worker_metrics_bind.is_none() {
            probes.route("/metrics", get(metrics))
        } else {
            probes
        };
        return probes
            .layer(middleware::from_fn(version_headers))
            .with_state(state);
    }
    let mcp = Router::new()
        .nest_service("/mcp", crate::mcp::service(state.clone()))
        .layer(middleware::from_fn_with_state(state.clone(), require_token))
        .layer(middleware::from_fn(require_compatible_client));
    probes
        .route("/install.sh", get(install_script::install_sh))
        .route(
            "/hooks/delivery/{hook_id}",
            axum::routing::post(delivery::webhook),
        )
        .route(
            "/hooks/task/{hook_id}",
            axum::routing::post(delivery::task_webhook),
        )
        .nest(
            "/v1",
            v1::routes()
                .merge(fleet::routes())
                .merge(operator::routes(state.clone()))
                .route_layer(middleware::from_fn_with_state(state.clone(), require_token))
                .merge(operator::spec_routes())
                .merge(enroll::routes())
                .merge(forge::routes())
                .merge(admin::routes(state.clone()))
                .layer(middleware::from_fn(require_compatible_client)),
        )
        .merge(crate::ui::routes(state.clone()))
        .merge(mcp)
        .with_state::<()>(state.clone())
        .merge(extensions)
        .layer(middleware::from_fn(version_headers))
        .layer(middleware::from_fn_with_state(
            state,
            timing::request_timing,
        ))
        .layer(compression())
}

/// gzip and brotli for responses whose client asks for them: HTML, CSS, JS, JSON and SVG.
/// Never for `text/event-stream` (`/ui/live`, `/v1/events`, MCP streams), which must reach
/// the client event by event, nor for images, fonts (WOFF2 is compressed already), gRPC or
/// bodies under 32 bytes.
fn compression()
-> tower_http::compression::CompressionLayer<impl tower_http::compression::Predicate> {
    use tower_http::compression::predicate::{NotForContentType, Predicate};
    tower_http::compression::CompressionLayer::new().compress_when(
        tower_http::compression::DefaultPredicate::new()
            .and(NotForContentType::SSE)
            .and(NotForContentType::const_new("font/")),
    )
}

/// Adds `X-Axl-Server-Version` and `X-Axl-Min-Client` to every response, probes included.
pub async fn version_headers(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert(
        crate::version::SERVER_VERSION_HEADER,
        header::HeaderValue::from_static(crate::version::VERSION),
    );
    h.insert(
        crate::version::MIN_CLIENT_HEADER,
        header::HeaderValue::from_static(crate::version::MIN_CLIENT),
    );
    res
}

/// 426 `{"error":"client_too_old", ...}` for a request whose `X-Axl-Client-Version` parses
/// and is below `MIN_CLIENT`. Runs before the token check; a request without the header
/// (scripts, older clients, the UI) is let through.
pub async fn require_compatible_client(req: Request, next: Next) -> Response {
    let client = req
        .headers()
        .get(crate::version::CLIENT_VERSION_HEADER)
        .and_then(|v| v.to_str().ok());
    if crate::version::client_too_old(client) {
        let client = client.unwrap_or_default().trim().to_string();
        let detail = format!(
            "this axl ({client}) is older than this server accepts (it needs {} or newer); \
             run `axl upgrade`",
            crate::version::MIN_CLIENT
        );
        return (
            StatusCode::UPGRADE_REQUIRED,
            Json(json!({
                "error": crate::version::TOO_OLD_ERROR,
                "detail": detail,
                "server_version": crate::version::VERSION,
                "min_client": crate::version::MIN_CLIENT,
            })),
        )
            .into_response();
    }
    next.run(req).await
}

/// Bearer-token middleware: a missing, unknown or revoked token is a 401
/// `{"error":"unauthorized"}`; a token over its rate limit is a 429
/// `{"error":"rate_limited"}` with `Retry-After` (opening an SSE stream counts as one
/// request); a request whose `X-Axl-Scope` names a scope the token is not granted is a 403
/// (`scope::check_scope`), and one admitted to a scope other than the state's own
/// (`AppState::scope_id`, when set) a 403 `{"error":"scope_not_served"}`; a token whose kind may not call the path is a 403
/// `{"error":"wrong_token_kind"}` (`fleet::admit`); otherwise the request carries `AuthToken`,
/// `AuthKind` and `RequestScope` extensions, and an operator token's request also
/// `operator::Operator`.
pub async fn require_token(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Response {
    let presented = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(bearer);
    let Some(presented) = presented else {
        return unauthorized();
    };
    // The token and its grants in one read: every request pays for this.
    match state.auth.verify_scoped(presented, state.clock.now()).await {
        Ok(Some(verified)) => {
            let (token, kind) = (verified.id, verified.kind);
            if let Err(retry_after) = state.rate_limit.check(token, state.clock.now()) {
                return rate_limited(retry_after);
            }
            // The full path, also under a nested router (`/v1` strips its prefix).
            let path = req
                .extensions()
                .get::<axum::extract::OriginalUri>()
                .map_or_else(|| req.uri().path().to_string(), |u| u.path().to_string());
            if !fleet::admit(kind, &path) {
                return ApiError::new(StatusCode::FORBIDDEN, "wrong_token_kind").into_response();
            }
            if kind == crate::domain::TokenKind::Operator {
                req.extensions_mut().insert(operator::Operator {
                    token,
                    role: verified.role,
                    label: verified.label,
                });
            }
            if let Some(refused) = scope::admit_granted(verified.scopes, &mut req) {
                return refused;
            }
            // This state's store reads and writes one scope: a grant for another is no use here.
            if let Some(served) = state.scope_id
                && req
                    .extensions()
                    .get::<scope::RequestScope>()
                    .is_some_and(|s| s.0.id != served.to_string())
            {
                return scope::not_served();
            }
            req.extensions_mut().insert(AuthToken(token));
            req.extensions_mut().insert(AuthKind(kind));
            next.run(req).await
        }
        Ok(None) => unauthorized(),
        Err(e) => ApiError::internal(e).into_response(),
    }
}

/// The token in an `Authorization: Bearer <token>` value (scheme case-insensitive).
pub(crate) fn bearer(value: &str) -> Option<&str> {
    let (scheme, token) = value.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

/// 429 `{"error":"rate_limited"}` with `Retry-After` in whole seconds.
pub(crate) fn rate_limited(retry_after: u64) -> Response {
    let mut res = ApiError::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited").into_response();
    res.headers_mut()
        .insert(header::RETRY_AFTER, header::HeaderValue::from(retry_after));
    res
}

fn unauthorized() -> Response {
    ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized").into_response()
}

/// Process liveness: answers whenever the server is up.
async fn healthz() -> &'static str {
    "ok"
}

/// Readiness: the store answers a trivial query. The body is `ok` (or 503 `store
/// unavailable`), unless the request accepts `application/json`: then it is
/// [`readiness_json`], which also says the process's role (`axl status` asks for it).
async fn readyz(State(state): State<AppState>, headers: header::HeaderMap) -> Response {
    let wants_json = headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.contains("application/json"));
    let ready = match state.store.ping().await {
        Ok(()) => true,
        Err(e) => {
            eprintln!("axl: readiness check failed: {e}");
            false
        }
    };
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    if wants_json {
        let mut body = readiness_json(&state, ready);
        if let Some(worker) = supervised_worker(&state) {
            // A worker that has not reported an address yet is unreachable too.
            let answer = match worker {
                Some(worker) => ask_worker(worker, "/readyz", Some("application/json")).await,
                None => None,
            };
            body["worker"] = answer
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_else(|| json!({ "status": "unreachable" }));
        }
        return (status, Json(body)).into_response();
    }
    if ready {
        "ok".into_response()
    } else {
        (status, "store unavailable").into_response()
    }
}

/// The JSON `/readyz` body: `status` (`ok` or `unavailable`), this process's `role` (`web`,
/// `worker` or `all`), the server `version`, and, where background work runs, `leader`:
/// whether this process holds the leader lease now (always true on SQLite).
pub fn readiness_json(state: &AppState, ready: bool) -> serde_json::Value {
    let role = state.config.role;
    let mut body = json!({
        "status": if ready { "ok" } else { "unavailable" },
        "role": role.name(),
        "version": crate::version::VERSION,
    });
    if role.runs_background() {
        body["leader"] = json!(state.leader.is_leader());
    }
    body
}

/// A JSON error response: `{"error": "<message>"}`.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    message: String,
    detail: Option<String>,
}

impl ApiError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            detail: None,
        }
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// A 500 whose detail goes to the server log, not to the client.
    pub fn internal(e: impl std::fmt::Display) -> Self {
        eprintln!("axl: internal error: {e}");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = json!({ "error": self.message });
        if let Some(detail) = self.detail {
            body["detail"] = json!(detail);
        }
        (self.status, Json(body)).into_response()
    }
}

/// The resolver `AppState::new` installs, and the providers it starts with. The resolver is
/// built when a GitHub credential can exist (an env token, an env App, or `AXL_SECRET_KEY`
/// for stored ones); the source starts on with an env token or App. `AXL_SECRET_KEY` alone
/// turns nothing on: it is set wherever delivery webhooks are, so stored credentials are
/// adopted later (`adopt_stored_credentials`). Writes start on with an env merge token or
/// App only, so a token-only server behaves as before.
#[allow(clippy::type_complexity)]
fn credentials_from_config(
    config: &ServerConfig,
    store: &Arc<dyn crate::store::Store>,
    clock: &Arc<dyn crate::clock::Clock>,
    metrics: &Arc<crate::metrics::Metrics>,
) -> (
    Option<Arc<crate::delivery::github::resolver::CredentialResolver>>,
    Option<(
        Arc<dyn crate::delivery::github::credentials::GithubCredentials>,
        Option<Arc<dyn crate::delivery::github::credentials::GithubCredentials>>,
    )>,
) {
    use crate::delivery::github::credentials::{GithubCredentials, PurposeTokens};
    use crate::delivery::github::resolver::CredentialResolver;
    let gh = &config.github;
    if gh.token.is_none() && gh.app.is_none() && config.secret_key.is_none() {
        return (None, None);
    }
    let resolver = Arc::new(
        CredentialResolver::new(
            store.clone(),
            clock.clone(),
            gh.api_url.clone(),
            PurposeTokens {
                read: gh.token.clone(),
                merge: gh.merge_token.clone(),
            },
            gh.app.clone(),
            gh.webhook_secret.clone(),
            config.secret_key.clone(),
        )
        .with_env_oauth(gh.app_oauth.clone())
        .with_metrics(metrics.clone()),
    );
    let github = (gh.token.is_some() || gh.app.is_some()).then(|| {
        let read = resolver.clone() as Arc<dyn GithubCredentials>;
        let merge = (gh.merge_token.is_some() || gh.app.is_some())
            .then(|| resolver.clone() as Arc<dyn GithubCredentials>);
        (read, merge)
    });
    (Some(resolver), github)
}

#[cfg(test)]
mod tests {
    use super::bearer;

    #[test]
    fn parses_bearer_header() {
        assert_eq!(bearer("Bearer axl_abc"), Some("axl_abc"));
        assert_eq!(bearer("bearer  axl_abc "), Some("axl_abc"));
        assert_eq!(bearer("Basic Zm9v"), None);
        assert_eq!(bearer("Bearer "), None);
        assert_eq!(bearer("axl_abc"), None);
    }
}
