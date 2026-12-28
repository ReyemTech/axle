//! Prometheus metrics: one [`Metrics`] per server, held in `AppState` and handed to the
//! services that count things. `GET /metrics` on the separate `AXL_METRICS_BIND` listener
//! encodes it as OpenMetrics text (see `http::metrics_router`).
//!
//! Every metric name starts `axl_`, counters end `_total`, and every label value comes from
//! a closed set (`as_str` of a domain enum), so the number of series is bounded. The one
//! exception is `axl_account_limit_used_percent`, whose `host`, `harness` and `account`
//! (the hashed account ref) are bounded by the enrolled machines.
//!
//! Gauges that describe stored state (tasks, queue, sessions, handoffs, delegations, limits,
//! unread) are read by the leader at scrape time, at most once per [`SCRAPE_CACHE`], so a fast
//! scraper cannot load the database.

use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use prometheus_client::encoding::{EncodeLabelSet, EncodeLabelValue, LabelValueEncoder};
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::histogram::Histogram;
use prometheus_client::metrics::info::Info;
use prometheus_client::registry::Registry;

use time::{Duration, OffsetDateTime};

use crate::domain::{HandoffState, TaskStatus, WakeOutcome, WakeTrigger};
use crate::http::Shutdown;
use crate::service::autonomy::rules::Hold;
use crate::service::leader::LeaderLease;
use crate::store::{DbStats, DelegationStatus, MetricsCounts, Recipient, Store};

/// How long scrape-time gauges are reused before the store is read again.
pub const SCRAPE_CACHE: Duration = Duration::seconds(15);

/// How long `axl_table_rows` is reused before the tables are counted again: under a minute,
/// so a once-a-minute scraper gets a fresh reading every time.
pub const TABLE_ROWS_CACHE: Duration = Duration::seconds(50);

/// The open delegation statuses `axl_delegations_open` reports (`done` is not open).
const OPEN_DELEGATIONS: [DelegationStatus; 3] = [
    DelegationStatus::Active,
    DelegationStatus::Quiet,
    DelegationStatus::Lost,
];

/// The `Content-Type` of an encoded registry.
pub const CONTENT_TYPE: &str = "application/openmetrics-text; version=1.0.0; charset=utf-8";

/// Labels of `axl_build_info`.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct BuildLabels {
    version: &'static str,
}

/// Labels of `axl_wakes_total`.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct WakeLabels {
    pub trigger: WakeTrigger,
    pub outcome: WakeOutcome,
}

impl EncodeLabelValue for WakeTrigger {
    fn encode(&self, encoder: &mut LabelValueEncoder) -> Result<(), std::fmt::Error> {
        encoder.write_str(self.as_str())
    }
}

impl EncodeLabelValue for WakeOutcome {
    fn encode(&self, encoder: &mut LabelValueEncoder) -> Result<(), std::fmt::Error> {
        encoder.write_str(self.as_str())
    }
}

/// Which SSE endpoint a subscriber is on (`axl_sse_subscribers{stream}`).
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum SseStream {
    /// `GET /ui/live`: an open web UI page.
    Ui,
    /// `GET /v1/events`: an agent session's bridge.
    V1,
}

impl SseStream {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ui => "ui",
            Self::V1 => "v1",
        }
    }
}

impl EncodeLabelValue for SseStream {
    fn encode(&self, encoder: &mut LabelValueEncoder) -> Result<(), std::fmt::Error> {
        encoder.write_str(self.as_str())
    }
}

/// Labels of `axl_sse_subscribers`.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct SseLabels {
    stream: SseStream,
}

/// Labels of `axl_tasks`.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct TaskLabels {
    status: &'static str,
}

/// Labels of `axl_handoffs`.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct HandoffLabels {
    state: &'static str,
}

/// Labels of `axl_delegations_open`.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct DelegationLabels {
    status: &'static str,
}

/// Labels of `axl_account_limit_used_percent`: one window of one harness login.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct LimitLabels {
    host: String,
    harness: String,
    /// The stored account ref (a SHA-256 prefix or `default`), never the raw account id.
    account: String,
    window_minutes: i64,
}

/// Labels of `axl_autonomy_held_tasks`: a [`Hold::code`].
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct HeldLabels {
    reason: &'static str,
}

/// What an autonomy pass did (`axl_autonomy_actions_total{action}`).
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum AutonomyAction {
    /// A resume nudge went out.
    Nudged,
    /// A task was blocked on the human after its nudges went unanswered.
    Blocked,
    /// An open task was routed to a session (pick up, chain).
    Routed,
}

impl AutonomyAction {
    pub const ALL: [Self; 3] = [Self::Nudged, Self::Blocked, Self::Routed];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nudged => "nudged",
            Self::Blocked => "blocked",
            Self::Routed => "routed",
        }
    }
}

impl EncodeLabelValue for AutonomyAction {
    fn encode(&self, encoder: &mut LabelValueEncoder) -> Result<(), std::fmt::Error> {
        encoder.write_str(self.as_str())
    }
}

/// Labels of `axl_autonomy_actions_total`.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct ActionLabels {
    action: AutonomyAction,
}

/// Labels of `axl_job_restarts_total`: the supervised job or subscriber's name.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct JobLabels {
    job: String,
}

/// Labels of `axl_handoff_transitions_total`: the state moved to.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct TransitionLabels {
    to: &'static str,
}

/// How GitHub answered one request (`axl_github_requests_total{result}`).
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum GithubResult {
    /// Any answer but a `304`: a body, or an error status.
    Sent,
    /// A `304`: nothing changed since the stored ETag.
    NotModified,
}

impl GithubResult {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sent => "sent",
            Self::NotModified => "not_modified",
        }
    }
}

impl EncodeLabelValue for GithubResult {
    fn encode(&self, encoder: &mut LabelValueEncoder) -> Result<(), std::fmt::Error> {
        encoder.write_str(self.as_str())
    }
}

/// Labels of `axl_github_requests_total`.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct GithubLabels {
    result: GithubResult,
}

/// Labels of `axl_github_request_seconds`: which call sent the request, from a closed set
/// named at each send site (`graphql`, `rest`, `merge_sync`, `app_token`, ...).
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct EndpointLabels {
    endpoint: &'static str,
}

/// Labels of `axl_webhook_process_seconds`: how a queued forge delivery was settled, one of
/// `done`, `retry` and `dead`.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct WebhookProcessLabels {
    result: &'static str,
}

/// The buckets of `axl_webhook_process_seconds`, in seconds: 0.1 s to an hour (a retried
/// delivery waits out its backoff).
const WEBHOOK_PROCESS_BUCKETS: [f64; 8] = [0.1, 0.5, 2.5, 10.0, 30.0, 120.0, 600.0, 3600.0];

fn webhook_process_histogram() -> Histogram {
    Histogram::new(WEBHOOK_PROCESS_BUCKETS)
}

/// Labels of `axl_store_query_seconds`: the `Store` trait method's name.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct StoreLabels {
    method: &'static str,
}

/// The buckets of `axl_store_query_seconds`, in seconds: 0.5 ms to 2.5 s. Ten, because
/// every one of the ~190 store methods gets its own histogram; 25 ms and 100 ms split the
/// 10 to 250 ms range where most slow production queries land.
pub const STORE_QUERY_BUCKETS: [f64; 10] = [
    0.0005, 0.001, 0.0025, 0.01, 0.025, 0.05, 0.1, 0.25, 1.0, 2.5,
];

fn store_query_histogram() -> Histogram {
    Histogram::new(STORE_QUERY_BUCKETS)
}

/// Labels of `axl_http_request_seconds`: the matched route pattern (`/ui/tasks/{id}`, never
/// the raw path; `unmatched` when no route matched), the method and the status code.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct HttpLabels {
    route: String,
    method: String,
    status: u16,
}

/// The buckets of `axl_http_request_seconds`, in seconds: 5 ms to 10 s. 1.5 s and 5 s are
/// there so a latency alert can name either threshold exactly.
pub const HTTP_REQUEST_BUCKETS: [f64; 12] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 1.5, 2.5, 5.0, 10.0,
];

fn http_request_histogram() -> Histogram {
    Histogram::new(HTTP_REQUEST_BUCKETS)
}

/// Labels of `axl_store_calls_per_request`: the matched route pattern, as in
/// `axl_http_request_seconds`.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct RouteLabels {
    route: String,
}

/// The buckets of `axl_store_calls_per_request`: how many store calls one request made.
pub const STORE_CALLS_BUCKETS: [f64; 10] =
    [1.0, 2.0, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0];

fn store_calls_histogram() -> Histogram {
    Histogram::new(STORE_CALLS_BUCKETS)
}

/// The buckets of `axl_tick_seconds`, in seconds: 1 ms to 30 s (a delivery engine tick
/// waits on the network).
pub const TICK_BUCKETS: [f64; 8] = [0.001, 0.005, 0.025, 0.1, 0.5, 2.5, 10.0, 30.0];

fn tick_histogram() -> Histogram {
    Histogram::new(TICK_BUCKETS)
}

/// A background loop whose passes `axl_tick_seconds{loop}` times.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum TickLoop {
    /// `WakeService::tick`: expired reservations, deferred wakes, the queue.
    Wake,
    /// `AutonomyService::tick`: one autonomy pass (a pass skipped because one is running
    /// is not timed).
    Autonomy,
    /// `HandoffService::tick`: handoff expiry, dead sessions and continue prompts.
    Handoff,
    /// `Engine::tick_once`: one delivery engine tick (drain, project, rule pass).
    DeliveryEngine,
    /// One read of the event outbox by the relay (`events::relay_outbox`), which hands
    /// other replicas' events to this one's subscribers.
    OutboxRelay,
    /// `AutonomyService::publish`: one autonomy status snapshot computed and published.
    AutonomySnapshot,
    /// One outbox prune (`WakeService::prune_outbox`), when `AXL_OUTBOX_RETENTION_DAYS`
    /// is on.
    OutboxPrune,
}

impl TickLoop {
    pub const ALL: [Self; 7] = [
        Self::Wake,
        Self::Autonomy,
        Self::Handoff,
        Self::DeliveryEngine,
        Self::OutboxRelay,
        Self::AutonomySnapshot,
        Self::OutboxPrune,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Wake => "wake",
            Self::Autonomy => "autonomy",
            Self::Handoff => "handoff",
            Self::DeliveryEngine => "delivery_engine",
            Self::OutboxRelay => "outbox_relay",
            Self::AutonomySnapshot => "autonomy_snapshot",
            Self::OutboxPrune => "outbox_prune",
        }
    }
}

impl EncodeLabelValue for TickLoop {
    fn encode(&self, encoder: &mut LabelValueEncoder) -> Result<(), std::fmt::Error> {
        encoder.write_str(self.as_str())
    }
}

/// Labels of `axl_tick_seconds`.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct TickLabels {
    r#loop: TickLoop,
}

/// The buckets of `axl_db_pool_acquire_seconds`, in seconds: 0.1 ms to 5 s (sqlx gives up
/// after 30 s by default).
pub const POOL_ACQUIRE_BUCKETS: [f64; 9] =
    [0.0001, 0.0005, 0.001, 0.005, 0.025, 0.1, 0.5, 1.0, 5.0];

/// Labels of `axl_db_pool_connections`.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct PoolLabels {
    state: &'static str,
}

/// Labels of `axl_table_rows`: a `store::GROWING_TABLES` entry.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct TableLabels {
    table: &'static str,
}

/// No labels: a family of one series, so a gauge can stay out of the output until its
/// first reading (a plain `Gauge` would show a misleading `0`).
type Unlabelled = [(&'static str, &'static str); 0];

/// The server's metrics and the registry that encodes them. Cheap to share as
/// `Arc<Metrics>`; every update is an atomic operation.
pub struct Metrics {
    registry: Registry,
    stored_state: Registry,
    leader: Gauge,
    wakes: Family<WakeLabels, Counter>,
    sse_subscribers: Family<SseLabels, Gauge>,
    tasks: Family<TaskLabels, Gauge>,
    wake_queue_depth: Gauge,
    pending_wakes: Gauge,
    sessions_live: Gauge,
    handoffs: Family<HandoffLabels, Gauge>,
    delegations_open: Family<DelegationLabels, Gauge>,
    account_limits: Family<LimitLabels, Gauge<f64, AtomicU64>>,
    human_unread: Gauge,
    scrape_errors: Counter,
    autonomy_held: Family<HeldLabels, Gauge>,
    autonomy_actions: Family<ActionLabels, Counter>,
    handoff_transitions: Family<TransitionLabels, Counter>,
    job_restarts: Family<JobLabels, Counter>,
    github_requests: Family<GithubLabels, Counter>,
    github_rate_remaining: Family<Unlabelled, Gauge>,
    github_request_seconds: Family<EndpointLabels, Histogram, fn() -> Histogram>,
    webhook_process_seconds: Family<WebhookProcessLabels, Histogram, fn() -> Histogram>,
    store_queries: Family<StoreLabels, Histogram, fn() -> Histogram>,
    http_requests: Family<HttpLabels, Histogram, fn() -> Histogram>,
    store_calls: Family<RouteLabels, Histogram, fn() -> Histogram>,
    ticks: Family<TickLabels, Histogram, fn() -> Histogram>,
    tick_errors: Family<TickLabels, Counter>,
    db_pool_connections: Family<PoolLabels, Gauge>,
    db_pool_size: Family<Unlabelled, Gauge>,
    db_pool_acquire: Histogram,
    table_rows: Family<TableLabels, Gauge>,
    sqlite_wal_bytes: Family<Unlabelled, Gauge>,
    process_resident_memory: Family<Unlabelled, Gauge>,
    process_open_fds: Family<Unlabelled, Gauge>,
    runtime_worker_threads: Family<Unlabelled, Gauge>,
    /// The last hour of readings for `/ui/admin/health`, fed from the same calls as the
    /// series above (see `crate::health`).
    health: crate::health::HealthWindow,
    /// Held across the reads and the encode so concurrent scrapes share one refresh.
    refreshed: tokio::sync::Mutex<ScrapeCache>,
}

#[derive(Default)]
struct ScrapeCache {
    counts_at: Option<OffsetDateTime>,
    tables_at: Option<OffsetDateTime>,
    term: Option<Shutdown>,
}

impl std::fmt::Debug for Metrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Metrics").finish_non_exhaustive()
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl Metrics {
    /// Metrics whose health window reads the system clock.
    pub fn new() -> Self {
        Self::with_clock(Arc::new(crate::clock::SystemClock))
    }

    /// Metrics whose health window reads `clock` (the server's, so a test clock moves it).
    pub fn with_clock(clock: Arc<dyn crate::clock::Clock>) -> Self {
        let mut registry = Registry::with_prefix("axl");
        let mut stored_state = Registry::with_prefix("axl");
        let leader = Gauge::default();
        registry.register(
            "leader",
            "Whether this replica holds the background-work lease",
            leader.clone(),
        );
        registry.register(
            "build",
            "The running axl version; always 1",
            Info::new(BuildLabels {
                version: crate::version::VERSION,
            }),
        );
        let wakes = Family::<WakeLabels, Counter>::default();
        registry.register(
            "wakes",
            "Wake attempts logged, by what caused them and how they turned out",
            wakes.clone(),
        );
        let sse_subscribers = Family::<SseLabels, Gauge>::default();
        registry.register(
            "sse_subscribers",
            "Open server-sent event streams, by endpoint",
            sse_subscribers.clone(),
        );
        // Both streams are listed from the start, so a dashboard sees 0 rather than no data.
        for stream in [SseStream::Ui, SseStream::V1] {
            let _ = sse_subscribers.get_or_create(&SseLabels { stream });
        }
        let tasks = Family::<TaskLabels, Gauge>::default();
        stored_state.register("tasks", "Tasks by status", tasks.clone());
        for status in TaskStatus::ALL {
            let _ = tasks.get_or_create(&TaskLabels {
                status: status.as_str(),
            });
        }
        let wake_queue_depth = Gauge::default();
        stored_state.register(
            "wake_queue_depth",
            "Tasks waiting for a wake to place them with a session",
            wake_queue_depth.clone(),
        );
        let pending_wakes = Gauge::default();
        stored_state.register(
            "pending_wakes",
            "Deferred wakes waiting for their session to be reachable",
            pending_wakes.clone(),
        );
        let sessions_live = Gauge::default();
        stored_state.register(
            "sessions_live",
            "Sessions with a heartbeat within the presence window",
            sessions_live.clone(),
        );
        let handoffs = Family::<HandoffLabels, Gauge>::default();
        stored_state.register(
            "handoffs",
            "Session handoffs by state: every live one, plus terminal ones from the last 24 hours",
            handoffs.clone(),
        );
        for state in HandoffState::ALL {
            let _ = handoffs.get_or_create(&HandoffLabels {
                state: state.as_str(),
            });
        }
        let delegations_open = Family::<DelegationLabels, Gauge>::default();
        stored_state.register(
            "delegations_open",
            "Open subagent delegations by status",
            delegations_open.clone(),
        );
        for status in OPEN_DELEGATIONS {
            let _ = delegations_open.get_or_create(&DelegationLabels {
                status: status.as_str(),
            });
        }
        let account_limits = Family::<LimitLabels, Gauge<f64, AtomicU64>>::default();
        stored_state.register(
            "account_limit_used_percent",
            "The latest reported use of each harness login's rate-limit window, in percent",
            account_limits.clone(),
        );
        let human_unread = Gauge::default();
        stored_state.register(
            "human_unread",
            "Unread messages in the human owner's inbox",
            human_unread.clone(),
        );
        let scrape_errors = Counter::default();
        registry.register(
            "scrape_errors",
            "Store reads for scrape-time gauges that failed (the scrape still answers)",
            scrape_errors.clone(),
        );
        let autonomy_held = Family::<HeldLabels, Gauge>::default();
        registry.register(
            "autonomy_held_tasks",
            "Tasks autonomy did not move in its last pass, by the hold that stopped it",
            autonomy_held.clone(),
        );
        for reason in Hold::CODES {
            let _ = autonomy_held.get_or_create(&HeldLabels { reason });
        }
        let autonomy_actions = Family::<ActionLabels, Counter>::default();
        registry.register(
            "autonomy_actions",
            "What autonomy passes did: resume nudges sent, tasks blocked, tasks routed",
            autonomy_actions.clone(),
        );
        for action in AutonomyAction::ALL {
            let _ = autonomy_actions.get_or_create(&ActionLabels { action });
        }
        let handoff_transitions = Family::<TransitionLabels, Counter>::default();
        registry.register(
            "handoff_transitions",
            "Session handoffs moved to a state, by the state moved to",
            handoff_transitions.clone(),
        );
        let job_restarts = Family::<JobLabels, Counter>::default();
        registry.register(
            "job_restarts",
            "Restarts of a supervised background job or event subscriber after it failed or \
             panicked, by name",
            job_restarts.clone(),
        );
        let github_requests = Family::<GithubLabels, Counter>::default();
        registry.register(
            "github_requests",
            "Conditional GitHub reads the GitHub client sent, by how GitHub answered",
            github_requests.clone(),
        );
        for result in [GithubResult::Sent, GithubResult::NotModified] {
            let _ = github_requests.get_or_create(&GithubLabels { result });
        }
        let github_rate_remaining = Family::<Unlabelled, Gauge>::default();
        registry.register(
            "github_rate_limit_remaining",
            "GitHub's x-ratelimit-remaining on the GitHub client's last response that carried it",
            github_rate_remaining.clone(),
        );
        let github_request_seconds =
            Family::<EndpointLabels, Histogram, fn() -> Histogram>::new_with_constructor(
                http_request_histogram,
            );
        registry.register(
            "github_request_seconds",
            "Time each GitHub API request took until its response headers, by endpoint",
            github_request_seconds.clone(),
        );
        let webhook_process_seconds =
            Family::<WebhookProcessLabels, Histogram, fn() -> Histogram>::new_with_constructor(
                webhook_process_histogram,
            );
        registry.register(
            "webhook_process_seconds",
            "Time from a forge delivery's receipt to each settle of its queued work, by result",
            webhook_process_seconds.clone(),
        );
        let store_queries =
            Family::<StoreLabels, Histogram, fn() -> Histogram>::new_with_constructor(
                store_query_histogram,
            );
        registry.register(
            "store_query_seconds",
            "Time each Store method took, by the trait method's name",
            store_queries.clone(),
        );
        let http_requests =
            Family::<HttpLabels, Histogram, fn() -> Histogram>::new_with_constructor(
                http_request_histogram,
            );
        registry.register(
            "http_request_seconds",
            "Time each HTTP request took until its response headers, by route, method and status",
            http_requests.clone(),
        );
        let store_calls = Family::<RouteLabels, Histogram, fn() -> Histogram>::new_with_constructor(
            store_calls_histogram,
        );
        registry.register(
            "store_calls_per_request",
            "Store calls each HTTP request made, by route",
            store_calls.clone(),
        );
        let ticks = Family::<TickLabels, Histogram, fn() -> Histogram>::new_with_constructor(
            tick_histogram,
        );
        registry.register(
            "tick_seconds",
            "Time each background loop's pass took, by loop",
            ticks.clone(),
        );
        let tick_errors = Family::<TickLabels, Counter>::default();
        registry.register(
            "tick_errors",
            "Background loop passes that failed, by loop",
            tick_errors.clone(),
        );
        // Every loop is listed from the start, so an alert on an increase sees 0, not no data.
        for r#loop in TickLoop::ALL {
            let _ = tick_errors.get_or_create(&TickLabels { r#loop });
        }
        let db_pool_connections = Family::<PoolLabels, Gauge>::default();
        registry.register(
            "db_pool_connections",
            "Connections of the database pool, checked out (in_use) or idle, at the scrape",
            db_pool_connections.clone(),
        );
        let db_pool_size = Family::<Unlabelled, Gauge>::default();
        registry.register(
            "db_pool_size",
            "The most connections the database pool opens (AXL_DB_POOL_SIZE)",
            db_pool_size.clone(),
        );
        let db_pool_acquire = Histogram::new(POOL_ACQUIRE_BUCKETS);
        registry.register(
            "db_pool_acquire_seconds",
            "Time each database operation waited for a pool connection",
            db_pool_acquire.clone(),
        );
        let table_rows = Family::<TableLabels, Gauge>::default();
        stored_state.register(
            "table_rows",
            "Rows in the tables that grow with use (Postgres: the live-row estimate)",
            table_rows.clone(),
        );
        let sqlite_wal_bytes = Family::<Unlabelled, Gauge>::default();
        registry.register(
            "sqlite_wal_bytes",
            "Size of the SQLite write-ahead log file (SQLite only)",
            sqlite_wal_bytes.clone(),
        );
        let process_resident_memory = Family::<Unlabelled, Gauge>::default();
        registry.register(
            "process_resident_memory_bytes",
            "Resident memory of this server process, read at every scrape (Linux and macOS)",
            process_resident_memory.clone(),
        );
        let process_open_fds = Family::<Unlabelled, Gauge>::default();
        registry.register(
            "process_open_fds",
            "Open file descriptors of this server process, read at every scrape (Linux and macOS)",
            process_open_fds.clone(),
        );
        let runtime_worker_threads = Family::<Unlabelled, Gauge>::default();
        registry.register(
            "runtime_worker_threads",
            "Worker threads of this process's async runtime (AXL_WORKER_THREADS, or one per core)",
            runtime_worker_threads.clone(),
        );
        Self {
            registry,
            stored_state,
            leader,
            wakes,
            sse_subscribers,
            tasks,
            wake_queue_depth,
            pending_wakes,
            sessions_live,
            handoffs,
            delegations_open,
            account_limits,
            human_unread,
            scrape_errors,
            autonomy_held,
            autonomy_actions,
            handoff_transitions,
            job_restarts,
            github_requests,
            github_rate_remaining,
            github_request_seconds,
            webhook_process_seconds,
            store_queries,
            http_requests,
            store_calls,
            ticks,
            tick_errors,
            db_pool_connections,
            db_pool_size,
            db_pool_acquire,
            table_rows,
            sqlite_wal_bytes,
            process_resident_memory,
            process_open_fds,
            runtime_worker_threads,
            health: crate::health::HealthWindow::new(clock),
            refreshed: tokio::sync::Mutex::new(ScrapeCache::default()),
        }
    }

    /// One scrape: the scrape-time gauges read from `store` (unless they were read less than
    /// [`SCRAPE_CACHE`] before `now`), then the registry encoded. Each failing read bumps
    /// `axl_scrape_errors_total` and leaves its gauges at their last values; the others are
    /// still updated. Concurrent scrapes take turns, so none encodes a half-updated read.
    pub async fn scrape(
        &self,
        store: &dyn Store,
        now: OffsetDateTime,
        presence_stale: Duration,
    ) -> String {
        let mut cache = self.refreshed.lock().await;
        self.refresh_scrape(store, now, presence_stale, &mut cache, true)
            .await;
        self.encode()
    }

    /// Only the leader reads and reports stored-state gauges. Every replica still reports
    /// process-local gauges, including pool counts, which require no database query.
    pub(crate) async fn scrape_replica(
        &self,
        store: &dyn Store,
        now: OffsetDateTime,
        presence_stale: Duration,
        lease: &LeaderLease,
    ) -> String {
        let mut cache = self.refreshed.lock().await;
        if cache.term.as_ref().is_some_and(Shutdown::is_triggered) {
            *cache = ScrapeCache::default();
        }
        let leading = if let Some(term) = lease.current() {
            cache.term = Some(term.clone());
            tokio::select! {
                biased;
                () = term.wait() => false,
                () = self.refresh_scrape(store, now, presence_stale, &mut cache, true) => {
                    !term.is_triggered()
                }
            }
        } else {
            false
        };
        if !leading {
            self.refresh_scrape(store, now, presence_stale, &mut cache, false)
                .await;
        }
        self.leader.set(i64::from(leading));
        self.encode_registries(leading)
    }

    async fn refresh_scrape(
        &self,
        store: &dyn Store,
        now: OffsetDateTime,
        presence_stale: Duration,
        cache: &mut ScrapeCache,
        leading: bool,
    ) {
        if leading
            && !cache
                .counts_at
                .is_some_and(|at| now >= at && now - at < SCRAPE_CACHE)
        {
            self.refresh(store, now, presence_stale).await;
            cache.counts_at = Some(now);
        }
        let tables_due = leading
            && !cache
                .tables_at
                .is_some_and(|at| now >= at && now - at < TABLE_ROWS_CACHE);
        match store.db_stats(tables_due).await {
            Ok(stats) => self.set_db_stats(&stats),
            Err(e) => self.scrape_error("db_stats", &e),
        }
        if tables_due {
            cache.tables_at = Some(now);
        }
        self.set_process_stats();
    }

    /// The process's resident memory and open descriptors; a reading the OS does not give
    /// leaves its gauge out of the output.
    fn set_process_stats(&self) {
        if let Some(bytes) = process::resident_bytes() {
            self.process_resident_memory
                .get_or_create(&[])
                .set(gauge_value(bytes));
        }
        if let Some(n) = process::open_fds() {
            self.process_open_fds.get_or_create(&[]).set(gauge_value(n));
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            self.runtime_worker_threads
                .get_or_create(&[])
                .set(gauge_value(runtime.metrics().num_workers() as u64));
        }
    }

    fn set_db_stats(&self, s: &DbStats) {
        let in_use = s.pool_size.saturating_sub(s.pool_idle);
        self.db_pool_connections
            .get_or_create(&PoolLabels { state: "in_use" })
            .set(i64::from(in_use));
        self.db_pool_connections
            .get_or_create(&PoolLabels { state: "idle" })
            .set(i64::from(s.pool_idle));
        self.db_pool_size
            .get_or_create(&[])
            .set(i64::from(s.pool_max));
        if let Some(rows) = &s.table_rows {
            for (table, n) in rows {
                self.table_rows
                    .get_or_create(&TableLabels { table })
                    .set(gauge_value(*n));
            }
        }
        if let Some(bytes) = s.sqlite_wal_bytes {
            self.sqlite_wal_bytes
                .get_or_create(&[])
                .set(gauge_value(bytes));
        }
    }

    /// Records one pool checkout's wait.
    pub fn pool_acquire(&self, waited: std::time::Duration) {
        self.db_pool_acquire.observe(waited.as_secs_f64());
        self.health.pool_acquire(waited);
    }

    /// The in-process health window (`/ui/admin/health`).
    pub fn health(&self) -> &crate::health::HealthWindow {
        &self.health
    }

    /// Open SSE streams on `stream` right now.
    pub fn sse_subscribers(&self, stream: SseStream) -> i64 {
        self.sse_subscribers
            .get_or_create(&SseLabels { stream })
            .get()
    }

    async fn refresh(&self, store: &dyn Store, now: OffsetDateTime, presence_stale: Duration) {
        match store.metrics_counts(now, now - presence_stale).await {
            Ok(counts) => self.set_counts(&counts),
            Err(e) => self.scrape_error("metrics_counts", &e),
        }
        match store.account_limits(None).await {
            Ok(limits) => {
                // A window that is no longer stored (swept) leaves the output.
                self.account_limits.clear();
                for l in limits {
                    self.account_limits
                        .get_or_create(&LimitLabels {
                            host: l.key.host,
                            harness: l.key.harness,
                            account: l.key.account_ref,
                            window_minutes: l.window.minutes,
                        })
                        .set(l.window.used_percent);
                }
            }
            Err(e) => self.scrape_error("account_limits", &e),
        }
        match store.unread_count(Recipient::Human, None).await {
            Ok(n) => {
                self.human_unread.set(i64::try_from(n).unwrap_or(i64::MAX));
            }
            Err(e) => self.scrape_error("unread_count", &e),
        }
    }

    fn set_counts(&self, c: &MetricsCounts) {
        for status in TaskStatus::ALL {
            let n = c
                .tasks
                .iter()
                .find(|(s, _)| *s == status)
                .map_or(0, |(_, n)| *n);
            self.tasks
                .get_or_create(&TaskLabels {
                    status: status.as_str(),
                })
                .set(gauge_value(n));
        }
        for state in HandoffState::ALL {
            let n = c
                .handoffs
                .iter()
                .find(|(s, _)| *s == state)
                .map_or(0, |(_, n)| *n);
            self.handoffs
                .get_or_create(&HandoffLabels {
                    state: state.as_str(),
                })
                .set(gauge_value(n));
        }
        for status in OPEN_DELEGATIONS {
            let n = c
                .delegations
                .iter()
                .find(|(s, _)| *s == status)
                .map_or(0, |(_, n)| *n);
            self.delegations_open
                .get_or_create(&DelegationLabels {
                    status: status.as_str(),
                })
                .set(gauge_value(n));
        }
        self.wake_queue_depth.set(gauge_value(c.queued_tasks));
        self.pending_wakes.set(gauge_value(c.pending_wakes));
        self.sessions_live.set(gauge_value(c.live_sessions));
    }

    fn scrape_error(&self, read: &str, e: &crate::store::StoreError) {
        self.scrape_errors.inc();
        eprintln!("axl: metrics: {read} failed: {e}");
    }

    /// Counts one logged wake attempt.
    pub fn wake(&self, trigger: WakeTrigger, outcome: WakeOutcome) {
        self.wakes
            .get_or_create(&WakeLabels { trigger, outcome })
            .inc();
    }

    /// Replaces `axl_autonomy_held_tasks` with one pass's holds: `held` maps a
    /// [`Hold::code`] to its task count; every other reason goes to 0.
    pub fn autonomy_held(&self, held: &std::collections::HashMap<&'static str, u64>) {
        for reason in Hold::CODES {
            self.autonomy_held
                .get_or_create(&HeldLabels { reason })
                .set(gauge_value(held.get(reason).copied().unwrap_or(0)));
        }
    }

    /// Counts `n` of one autonomy action.
    pub fn autonomy_actions(&self, action: AutonomyAction, n: u32) {
        self.autonomy_actions
            .get_or_create(&ActionLabels { action })
            .inc_by(u64::from(n));
    }

    /// Counts one handoff moved to `to`.
    pub fn handoff_transition(&self, to: HandoffState) {
        self.handoff_transitions
            .get_or_create(&TransitionLabels { to: to.as_str() })
            .inc();
    }

    /// Counts one restart of the supervised job or subscriber `job`.
    pub fn job_restart(&self, job: &str) {
        self.job_restarts
            .get_or_create(&JobLabels {
                job: job.to_string(),
            })
            .inc();
    }

    /// Counts one GitHub request by how it was answered.
    pub fn github_request(&self, result: GithubResult) {
        self.github_requests
            .get_or_create(&GithubLabels { result })
            .inc();
    }

    /// GitHub's last `x-ratelimit-remaining`.
    pub fn github_rate_remaining(&self, remaining: u32) {
        self.github_rate_remaining
            .get_or_create(&[])
            .set(i64::from(remaining));
    }

    /// Records one GitHub API request: `endpoint` names the send site, from a closed set.
    pub fn github_request_seconds(&self, endpoint: &'static str, took: std::time::Duration) {
        self.github_request_seconds
            .get_or_create(&EndpointLabels { endpoint })
            .observe(took.as_secs_f64());
    }

    /// Records one settle of a queued forge delivery: `result` is `done`, `retry` or `dead`;
    /// `took` runs from its receipt.
    pub fn webhook_process_seconds(&self, result: &'static str, took: std::time::Duration) {
        self.webhook_process_seconds
            .get_or_create(&WebhookProcessLabels { result })
            .observe(took.as_secs_f64());
    }

    /// Records one `Store` call: `method` is the trait method's name.
    pub fn store_query(&self, method: &'static str, took: std::time::Duration) {
        self.store_queries
            .get_or_create(&StoreLabels { method })
            .observe(took.as_secs_f64());
    }

    /// Records one HTTP request: `route` is the matched route pattern, never the raw path.
    pub fn http_request(&self, route: &str, method: &str, status: u16, took: std::time::Duration) {
        self.http_requests
            .get_or_create(&HttpLabels {
                route: route.to_string(),
                method: method.to_string(),
                status,
            })
            .observe(took.as_secs_f64());
    }

    /// Records how many store calls one HTTP request made: `route` as in [`Self::http_request`].
    pub fn store_calls(&self, route: &str, calls: u64) {
        self.store_calls
            .get_or_create(&RouteLabels {
                route: route.to_string(),
            })
            .observe(calls as f64);
    }

    /// Counts one failed pass of a background loop.
    pub fn tick_error(&self, r#loop: TickLoop) {
        self.tick_errors.get_or_create(&TickLabels { r#loop }).inc();
        self.health.tick_error(r#loop);
    }

    /// Runs one pass of `r#loop`: times it (an early return or a cancelled pass too) and
    /// counts it in `axl_tick_errors_total` when it fails.
    pub async fn timed_tick<T, E>(
        &self,
        r#loop: TickLoop,
        pass: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        let _timer = self.tick_timer(r#loop);
        let out = pass.await;
        if out.is_err() {
            self.tick_error(r#loop);
        }
        out
    }

    /// Records one pass of a background loop.
    pub fn tick(&self, r#loop: TickLoop, took: std::time::Duration) {
        self.ticks
            .get_or_create(&TickLabels { r#loop })
            .observe(took.as_secs_f64());
        self.health.tick(r#loop, took);
    }

    /// Times one pass of `r#loop` until the returned guard is dropped, so an early return
    /// or an error is timed too.
    pub fn tick_timer(&self, r#loop: TickLoop) -> TickTimer<'_> {
        TickTimer {
            metrics: self,
            r#loop,
            started: std::time::Instant::now(),
        }
    }

    /// Counts an open SSE stream until the returned guard is dropped.
    pub fn sse_subscriber(self: &Arc<Self>, stream: SseStream) -> SseGuard {
        self.sse_subscribers
            .get_or_create(&SseLabels { stream })
            .inc();
        SseGuard {
            metrics: self.clone(),
            stream,
        }
    }

    /// All registries as OpenMetrics text (ends with `# EOF`).
    pub fn encode(&self) -> String {
        self.encode_registries(true)
    }

    fn encode_registries(&self, leading: bool) -> String {
        use prometheus_client::encoding::text::{encode_eof, encode_registry};
        let mut out = String::new();
        encode_registry(&mut out, &self.registry).expect("writing to a String cannot fail");
        if leading {
            encode_registry(&mut out, &self.stored_state).expect("writing to a String cannot fail");
        }
        encode_eof(&mut out).expect("writing to a String cannot fail");
        out
    }
}

/// Process readings without a dependency: `/proc` on Linux, `proc_pidinfo` and `/dev/fd`
/// on macOS. `None` where neither applies.
mod process {
    #[cfg(target_os = "linux")]
    pub(super) fn resident_bytes() -> Option<u64> {
        // `/proc/self/statm`: size, resident, shared, … in pages.
        let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
        let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
        // SAFETY: sysconf has no preconditions.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        Some(pages * u64::try_from(page).ok().filter(|p| *p > 0)?)
    }

    #[cfg(target_os = "macos")]
    pub(super) fn resident_bytes() -> Option<u64> {
        let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
        let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        // SAFETY: proc_pidinfo writes at most `size` bytes into `info`, a buffer of that size.
        let n = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDTASKINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if n != size {
            return None;
        }
        // SAFETY: proc_pidinfo filled the whole struct (checked above).
        Some(unsafe { info.assume_init() }.pti_resident_size)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(super) fn resident_bytes() -> Option<u64> {
        None
    }

    /// Entries of the descriptor directory, less the one listing it.
    pub(super) fn open_fds() -> Option<u64> {
        let dir = if cfg!(target_os = "linux") {
            "/proc/self/fd"
        } else if cfg!(target_os = "macos") {
            "/dev/fd"
        } else {
            return None;
        };
        let n = std::fs::read_dir(dir).ok()?.count() as u64;
        Some(n.saturating_sub(1))
    }
}

fn gauge_value(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// One open SSE stream; dropping it (the stream ended or the client went away) takes it
/// off `axl_sse_subscribers`.
#[must_use = "the stream is only counted while the guard lives"]
pub struct SseGuard {
    metrics: Arc<Metrics>,
    stream: SseStream,
}

impl Drop for SseGuard {
    fn drop(&mut self) {
        self.metrics
            .sse_subscribers
            .get_or_create(&SseLabels {
                stream: self.stream,
            })
            .dec();
    }
}

/// One timed background pass (see [`Metrics::tick_timer`]); recorded when dropped.
#[must_use = "the pass is timed until the timer is dropped"]
pub struct TickTimer<'a> {
    metrics: &'a Metrics,
    r#loop: TickLoop,
    started: std::time::Instant,
}

impl Drop for TickTimer<'_> {
    fn drop(&mut self) {
        self.metrics.tick(self.r#loop, self.started.elapsed());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_build_info_wakes_and_sse() {
        let m = Arc::new(Metrics::new());
        m.wake(WakeTrigger::HumanPost, WakeOutcome::Sent);
        m.wake(WakeTrigger::HumanPost, WakeOutcome::Sent);
        let guard = m.sse_subscriber(SseStream::Ui);
        let text = m.encode();
        assert!(text.contains(&format!(
            "axl_build_info{{version=\"{}\"}} 1",
            crate::version::VERSION
        )));
        assert!(text.contains("axl_wakes_total{trigger=\"human_post\",outcome=\"sent\"} 2"));
        assert!(text.contains("axl_sse_subscribers{stream=\"ui\"} 1"));
        assert!(text.contains("axl_sse_subscribers{stream=\"v1\"} 0"));
        assert!(text.ends_with("# EOF\n"));
        drop(guard);
        assert!(m.encode().contains("axl_sse_subscribers{stream=\"ui\"} 0"));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn process_gauges_read_this_process() {
        let m = Metrics::new();
        assert!(!m.encode().contains("axl_process_resident_memory_bytes "));
        m.set_process_stats();
        let text = m.encode();
        let value = |name: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(&format!("{name} ")))
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or_else(|| panic!("{name} missing:\n{text}"))
        };
        // More than a megabyte resident, and at least stdin, stdout and stderr open.
        assert!(value("axl_process_resident_memory_bytes") > 1_048_576.0);
        assert!(value("axl_process_open_fds") >= 3.0);
    }
}
