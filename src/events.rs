//! Event bus (spec §10). Events go out over a local `tokio::sync::broadcast` channel and are
//! first written to the scoped `outbox` table. PostgreSQL LISTEN/NOTIFY relays committed rows
//! to other replicas; SQLite uses the same outbox with polling.
//!
//! Services publish after their transaction commits. Events are wake-up hints: a subscriber
//! that lags or misses one still finds everything durable through its inbox and the tasks.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch};

use crate::clock::Clock;
use crate::delivery::engine::model::{ForgeKind, ForgeRepo};
use crate::delivery::engine::queue::{enqueue_nudge, qualifying_repos};
use crate::delivery::links::RepoRef;
use crate::domain::{
    Address, AgentId, EnrollmentId, EnrollmentStatus, HandoffId, HandoffState, MessageId,
    PaneDriver, ProjectId, RequestState, SessionId, TaskEventKind, TaskId, TaskStatus, WakeOutcome,
    WakeTrigger,
};
use crate::settings::SettingScope;
use crate::store::{Store, StoreResult};

/// Events buffered per subscriber before it starts lagging.
const CAPACITY: usize = 1024;
const RELAY_POLL: Duration = Duration::from_millis(1500);
/// The relay's poll on a store with no LISTEN at all (SQLite): the only way another process
/// on the same file (the supervised `web` and `worker` children of `axl serve --role all`)
/// hears of an event, so SSE streams and wakes follow within a quarter second. One indexed
/// read per tick.
const NO_LISTEN_POLL: Duration = Duration::from_millis(250);
/// The relay's poll while a PostgreSQL LISTEN is connected: NOTIFY wakes it for every outbox
/// row, so the poll is only a safety net. SQLite, and Postgres while LISTEN is down, keep
/// [`RELAY_POLL`].
const RELAY_LISTEN_POLL: Duration = Duration::from_secs(30);
const RELAY_LOOKBACK: i64 = 256;
const RELAY_BATCH: u32 = 512;
const OUTBOX_ORIGIN: &str = "_axl_origin";

/// The additional recipients of a task change outside its home project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskAudience {
    pub owner_agent_id: Option<AgentId>,
    pub creator_agent_id: Option<AgentId>,
    pub extra_projects: Vec<ProjectId>,
}

/// Serialised as the variant's fields only (the variant is the SSE event name).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
#[non_exhaustive]
pub enum Event {
    MessageCreated {
        id: MessageId,
        to: Address,
        project_id: Option<ProjectId>,
    },
    TaskChanged {
        id: TaskId,
        project_id: ProjectId,
        status: TaskStatus,
        kind: TaskEventKind,
        /// Internal routing data carried in the outbox. Older rows can still route to the
        /// home project, which is the only audience recorded in their payload.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        audience: Option<TaskAudience>,
    },
    /// Messages left the human's inbox (archived, dismissed or answered).
    HumanArchived { archived: Vec<MessageId> },
    /// An enrollment (one-time code or device login) changed state.
    EnrollmentChanged {
        id: EnrollmentId,
        status: EnrollmentStatus,
    },
    /// A wake prompt for one session. Reaches only that session's `/v1/events` stream; the
    /// bridge types `text` into the harness.
    WakeRequested {
        session: SessionId,
        task: Option<TaskId>,
        trigger: WakeTrigger,
        text: String,
        /// Whether the wake may add input to a running turn (`turn/steer` and the like):
        /// the server sets it from the trigger (`service::wake::steer_ok`); the bridge never
        /// decides it. Absent from older servers, which is `false`: wait for the turn to end.
        #[serde(default)]
        steer_ok: bool,
        /// Unique to this wake request (`wake-<uuid>`), so a bridge that sees the same
        /// request twice delivers it once, while a new request with the same text is a new
        /// wake. Absent from older servers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        /// For a wake about a task in `planning`: the model to write the plan on
        /// (`work.planning_model`); a Codex bridge passes it on `turn/start`. Absent
        /// otherwise, and from older servers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    /// An autonomy prompt uses a distinct SSE name so older bridges cannot mistake it for
    /// an ordinary wake and bypass live reservation validation.
    AutonomyWakeRequested {
        session: SessionId,
        task: Option<TaskId>,
        trigger: WakeTrigger,
        text: String,
        #[serde(default)]
        steer_ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    /// A previously requested wake must not be delivered (for example, autonomy was
    /// disabled while its wake was queued in a bridge delivery lane).
    WakeCancelled { session: SessionId, id: String },
    /// How a wake attempt turned out. A UI hint only; no agent sees it.
    WakeResult {
        session: SessionId,
        task: Option<TaskId>,
        outcome: WakeOutcome,
    },
    /// A work request was filed. A UI hint for the needs-you panel; no agent sees it.
    RequestCreated {
        request: TaskId,
        project_id: ProjectId,
        state: RequestState,
    },
    /// The human approved or declined a work request. A UI hint; no agent sees it.
    RequestDecided {
        request: TaskId,
        project_id: ProjectId,
        approved: bool,
    },
    /// A local project was merged into `into` (adopting a git remote): its agents may now
    /// have other ids, so subscribers re-resolve who they are.
    ProjectMerged { from: ProjectId, into: ProjectId },
    /// The GitHub source's health changed (`scope` is `token` or a project id). UI only: the
    /// banner; never sent to agent sessions.
    DeliveryHealthChanged { scope: String, state: String },
    /// A session handoff changed state (session handoff design). UI only: the overview and
    /// Needs you re-read; never sent to agent sessions.
    HandoffChanged {
        session: SessionId,
        handoff: HandoffId,
        project_id: ProjectId,
        state: HandoffState,
    },
    /// Clear one session in place through its pane driver (session handoff, "Reset").
    /// Reaches only that session's `/v1/events` stream. It carries no text: the bridge types
    /// only the fixed `/clear` (and for Codex the fixed `text::CLEAR_FOLLOW_UP`), after it
    /// verified that the pane holds the session whose harness id hashes to `expect`.
    ResetRequested {
        session: SessionId,
        handoff: HandoffId,
        driver: PaneDriver,
        expect: Option<String>,
        /// Unique to this request (`reset-<uuid>`), so a bridge acts on it once.
        id: String,
    },
    /// A delivery engine tick did something: queued, finished or failed work items. At most
    /// one per tick. Only the Engine page re-reads on it; no agent stream gets it.
    EngineActivity {
        enqueued: usize,
        finished: usize,
        failed: usize,
    },
    /// The human set or reset a setting. Each process clears its settings cache on it (see
    /// `service::settings::spawn_cache_subscriber`); no page or agent stream gets it.
    /// `scope` is the settings scope as stored: `user` or a project id. The untagged
    /// payload `{scope, key}` never shadows an older variant because its fields are unique.
    SettingsChanged { scope: String, key: String },
    /// The worker's latest ambiguous PR matches, shared with API replicas for task pages.
    EngineCandidates {
        repo: String,
        candidates: crate::delivery::engine::handle::Candidates,
        refresh: Vec<TaskId>,
    },
    /// A worker-local GitHub engine should re-read this repository immediately.
    EngineNudge { repo: String },
    /// A session reported that its turn ended while deferred wakes were waiting.
    WakeSettled {
        session: SessionId,
        ended_at: time::OffsetDateTime,
    },
    /// Projects were imported from a GitHub App listing, hidden or shown, or stopped (or
    /// started again) being visible to an installation. UI only: the pickers and project
    /// lists re-read; never sent to agent sessions. `changed` counts the projects touched
    /// (at least 1); the field name is unique so the untagged payload maps back here.
    ProjectsChanged { changed: u64 },
    /// Autonomy's published status snapshot (`service::autonomy::snapshot`) says something
    /// new: open pages re-read what they show of it, and a process that does not publish
    /// re-reads the stored row. UI only; never sent to agent sessions. The field name is
    /// unique so the untagged payload maps back here.
    AutonomyStatusChanged {
        #[serde(with = "time::serde::rfc3339")]
        snapshot_at: time::OffsetDateTime,
    },
    /// The human ranked a task, or cleared its rank, in the board's Queue. UI only: open
    /// Queues re-read (`sse:board`); never sent to agent sessions, whose pick order reads the
    /// rank when it runs. The field name is unique so the untagged payload maps back here.
    QueueRanked { ranked: TaskId },
    /// A fleet hint for nodes (`GET /v1/fleet/stream`): `run_queued`, `run_cancel` or
    /// `node_drain`. Hints only; nodes also poll. `node` narrows it to one node; a
    /// `run_cancel` names its run, or the task whose live run the human ended. Never sent
    /// to agent sessions or the UI. The field name is unique so the untagged payload maps
    /// back here.
    FleetHint {
        fleet_hint: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node: Option<crate::domain::FleetNodeId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run: Option<crate::domain::FleetRunId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task: Option<TaskId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        drain: Option<bool>,
    },
    /// Synthetic reconnect signal; this event is never persisted to the outbox.
    Lagged { dropped: u64 },
}

impl Event {
    /// Rebuilds an event from an outbox row. The outbox kind is authoritative because the
    /// field-only payload format is serde-untagged and some variants share the same fields.
    pub fn from_outbox(kind: &str, payload: serde_json::Value) -> serde_json::Result<Self> {
        let event = if kind == "AutonomyWakeRequested" {
            match serde_json::from_value::<Event>(payload)? {
                Event::WakeRequested {
                    session,
                    task,
                    trigger,
                    text,
                    steer_ok,
                    id,
                    model,
                } => Event::AutonomyWakeRequested {
                    session,
                    task,
                    trigger,
                    text,
                    steer_ok,
                    id,
                    model,
                },
                event => event,
            }
        } else if kind == "ResetRequested" {
            #[derive(Deserialize)]
            struct ResetPayload {
                session: SessionId,
                handoff: HandoffId,
                driver: PaneDriver,
                expect: Option<String>,
                id: String,
            }
            let payload = serde_json::from_value::<ResetPayload>(payload)?;
            Event::ResetRequested {
                session: payload.session,
                handoff: payload.handoff,
                driver: payload.driver,
                expect: payload.expect,
                id: payload.id,
            }
        } else {
            serde_json::from_value::<Event>(payload)?
        };
        if event.name() != kind {
            return Err(<serde_json::Error as serde::de::Error>::custom(format!(
                "outbox kind {kind:?} does not match payload variant {}",
                event.name()
            )));
        }
        Ok(event)
    }

    /// `SettingsChanged` for `key` in `scope`.
    pub fn settings_changed(scope: SettingScope, key: &str) -> Self {
        Event::SettingsChanged {
            scope: scope.db_key(),
            key: key.to_string(),
        }
    }

    /// The variant name: the SSE `event:` field and the outbox `kind`.
    pub fn name(&self) -> &'static str {
        match self {
            Event::MessageCreated { .. } => "MessageCreated",
            Event::TaskChanged { .. } => "TaskChanged",
            Event::HumanArchived { .. } => "HumanArchived",
            Event::EnrollmentChanged { .. } => "EnrollmentChanged",
            Event::WakeRequested { .. } => "WakeRequested",
            Event::AutonomyWakeRequested { .. } => "AutonomyWakeRequested",
            Event::WakeCancelled { .. } => "WakeCancelled",
            Event::WakeResult { .. } => "WakeResult",
            Event::RequestCreated { .. } => "RequestCreated",
            Event::RequestDecided { .. } => "RequestDecided",
            Event::ProjectMerged { .. } => "ProjectMerged",
            Event::DeliveryHealthChanged { .. } => "DeliveryHealthChanged",
            Event::HandoffChanged { .. } => "HandoffChanged",
            Event::ResetRequested { .. } => "ResetRequested",
            Event::EngineActivity { .. } => "EngineActivity",
            Event::SettingsChanged { .. } => "SettingsChanged",
            Event::EngineNudge { .. } => "EngineNudge",
            Event::EngineCandidates { .. } => "EngineCandidates",
            Event::WakeSettled { .. } => "WakeSettled",
            Event::ProjectsChanged { .. } => "ProjectsChanged",
            Event::AutonomyStatusChanged { .. } => "AutonomyStatusChanged",
            Event::QueueRanked { .. } => "QueueRanked",
            Event::FleetHint { .. } => "FleetHint",
            Event::Lagged { .. } => "Lagged",
        }
    }

    /// Keeps internal routing data out of the public task-change payload.
    pub(crate) fn into_sse_data(mut self) -> String {
        if let Event::TaskChanged { audience, .. } = &mut self {
            *audience = None;
        }
        serde_json::to_string(&self).expect("events serialise")
    }

    pub fn project_id(&self) -> Option<ProjectId> {
        match *self {
            Event::MessageCreated { project_id, .. } => project_id,
            Event::TaskChanged { project_id, .. } => Some(project_id),
            Event::RequestCreated { project_id, .. } | Event::RequestDecided { project_id, .. } => {
                Some(project_id)
            }
            Event::ProjectMerged { into, .. } => Some(into),
            Event::HandoffChanged { project_id, .. } => Some(project_id),
            Event::SettingsChanged { ref scope, .. } => match SettingScope::from_db(scope) {
                Ok(SettingScope::Project(p)) => Some(p),
                Ok(SettingScope::User) | Err(_) => None,
            },
            Event::HumanArchived { .. }
            | Event::EnrollmentChanged { .. }
            | Event::WakeRequested { .. }
            | Event::AutonomyWakeRequested { .. }
            | Event::WakeCancelled { .. }
            | Event::WakeResult { .. }
            | Event::ResetRequested { .. }
            | Event::EngineActivity { .. }
            | Event::DeliveryHealthChanged { .. }
            | Event::EngineNudge { .. }
            | Event::EngineCandidates { .. }
            | Event::WakeSettled { .. }
            | Event::ProjectsChanged { .. }
            | Event::AutonomyStatusChanged { .. }
            | Event::QueueRanked { .. }
            | Event::FleetHint { .. }
            | Event::Lagged { .. } => None,
        }
    }
}

#[derive(Clone)]
pub struct EventBus {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    tx: broadcast::Sender<Event>,
    /// How many events this process has published or relayed from another replica: a
    /// reader that noted it before reading knows its read is current while it is unchanged
    /// (`published`).
    published: Arc<std::sync::atomic::AtomicU64>,
    /// Changes after each event is durable and before broadcast. In-process subscribers such
    /// as the UI use this as a generation for fragments shared by requests.
    generation: Arc<std::sync::atomic::AtomicU64>,
    /// Publishes under way: counted before the event's time is read, until it is broadcast
    /// (or failed). See [`EventBus::settled`].
    in_flight: Arc<std::sync::atomic::AtomicUsize>,
    local_tx: broadcast::Sender<Event>,
    origin: uuid::Uuid,
    relay_ready: watch::Receiver<bool>,
    /// The GitHub host the delivery engine reads, once the GitHub source is on
    /// (`enable_engine_nudges`): a task change then nudges the engine for its PRs' repos.
    /// Shared by every clone, so services built before the source turned on see it.
    engine_host: Arc<std::sync::RwLock<Option<String>>>,
}

/// Counts one publish as under way until dropped.
struct InFlight(Arc<std::sync::atomic::AtomicUsize>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl EventBus {
    pub fn new(store: Arc<dyn Store>, clock: Arc<dyn Clock>) -> Self {
        Self::build(store, clock, None)
    }

    /// [`Self::new`], with the outbox relay's reads timed in
    /// `axl_tick_seconds{loop="outbox_relay"}` and its failures counted in
    /// `axl_tick_errors_total`.
    pub fn with_metrics(
        store: Arc<dyn Store>,
        clock: Arc<dyn Clock>,
        metrics: Arc<crate::metrics::Metrics>,
    ) -> Self {
        Self::build(store, clock, Some(metrics))
    }

    fn build(
        store: Arc<dyn Store>,
        clock: Arc<dyn Clock>,
        metrics: Option<Arc<crate::metrics::Metrics>>,
    ) -> Self {
        let (tx, _) = broadcast::channel(CAPACITY);
        let (local_tx, _) = broadcast::channel(CAPACITY);
        let (ready_tx, relay_ready) = watch::channel(false);
        let origin = uuid::Uuid::now_v7();
        let published: Arc<std::sync::atomic::AtomicU64> = Arc::default();
        let generation: Arc<std::sync::atomic::AtomicU64> = Arc::default();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(relay_outbox(
                store.clone(),
                tx.downgrade(),
                origin,
                ready_tx,
                published.clone(),
                generation.clone(),
                metrics,
            ));
        } else {
            ready_tx.send_replace(true);
        }
        Self {
            store,
            clock,
            tx,
            published,
            generation,
            in_flight: Arc::default(),
            local_tx,
            origin,
            relay_ready,
            engine_host: Arc::default(),
        }
    }

    /// The delivery engine runs for GitHub at `host` (`AppState::with_github`): from now on a
    /// task's status change nudges it for each repo of the task's PRs (`Notifier::changed`).
    pub fn enable_engine_nudges(&self, host: String) {
        *self
            .engine_host
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(host);
    }

    /// The host `enable_engine_nudges` set; `None` while the GitHub source is off.
    pub fn engine_host(&self) -> Option<String> {
        self.engine_host
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// How many events have been published or relayed so far. Counted after the outbox
    /// write (the change has committed) and before subscribers hear of it, so a value read
    /// before a read of the store that is still the same afterwards means no event came in
    /// between.
    pub fn published(&self) -> u64 {
        self.published.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The in-process generation of durable events, advanced before broadcasting each event.
    pub fn generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Wait until the relay has taken its initial scoped cursor, so events published after
    /// startup cannot be mistaken for the outbox's pre-existing backlog.
    pub async fn wait_relay_ready(&self) {
        let mut ready = self.relay_ready.clone();
        while !*ready.borrow() && ready.changed().await.is_ok() {}
    }

    /// Writes the outbox row, then broadcasts to current subscribers (having none is fine).
    pub async fn publish(&self, event: Event) -> StoreResult<()> {
        self.wait_relay_ready().await;
        if matches!(event, Event::Lagged { .. }) {
            return Err(crate::store::StoreError::Unsupported(
                "synthetic lag signals cannot be persisted",
            ));
        }
        // Counted before the time is read and until the broadcast: a time read while none
        // is under way is later than every outbox row not yet broadcast (`settled`).
        self.in_flight
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let _in_flight = InFlight(self.in_flight.clone());
        let mut payload = serde_json::to_value(&event).expect("events serialise");
        payload
            .as_object_mut()
            .expect("event payloads are objects")
            .insert(OUTBOX_ORIGIN.into(), self.origin.to_string().into());
        self.store
            .insert_outbox(event.name(), event.project_id(), &payload, self.clock.now())
            .await?;
        self.published
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // The row is durable now. Advance before waking subscribers so a handler triggered
        // by this broadcast cannot observe the prior generation and reuse stale markup.
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let _ = self.tx.send(event.clone());
        let _ = self.local_tx.send(event);
        Ok(())
    }

    /// Persist a request for the elected delivery engine to re-read one repository, from
    /// `origin` (the owner's `Manual`, or a task change's `Rule`).
    pub async fn nudge_engine(
        &self,
        host: &str,
        repo: &RepoRef,
        origin: crate::store::WorkOrigin,
    ) -> StoreResult<bool> {
        // Keep nudges within the same set of repositories the engine reconciles. This
        // avoids creating durable work for projects that are untracked or no longer
        // eligible for delivery.
        let target = ForgeRepo {
            forge: ForgeKind::Github,
            host: host.to_string(),
            path: repo.to_string(),
        };
        let now = self.clock.now();
        let qualifying = qualifying_repos(&*self.store, host, now).await?;
        if !qualifying.iter().any(|candidate| {
            candidate.forge == target.forge && candidate.path.eq_ignore_ascii_case(&target.path)
        }) {
            return Ok(false);
        }
        // Queue the actual work before broadcasting a hint. That keeps Recheck durable even
        // when the elected engine is starting or temporarily disconnected from this bus.
        enqueue_nudge(&*self.store, &target, origin, now).await?;
        self.emit(Event::EngineNudge {
            repo: repo.to_string(),
        })
        .await;
        Ok(true)
    }

    /// `publish` for callers whose write has already committed: a failure is logged, not
    /// returned, so the caller does not report (and retry) a change that did happen.
    pub async fn emit(&self, event: Event) {
        if let Err(e) = self.publish(event).await {
            eprintln!("axl: failed to publish event: {e}");
        }
    }

    /// No publish is under way: every event whose time was read before this call has been
    /// written to the outbox and broadcast. A `/v1/events` position (`Cursor`) is read
    /// first and issued only when this holds, so an outbox write slow to commit (a busy
    /// SQLite write lock) is never stamped before a position a replay starts from.
    pub fn settled(&self) -> bool {
        self.in_flight.load(std::sync::atomic::Ordering::SeqCst) == 0
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }

    /// Events written by this replica only. Side-effect subscribers such as handoff must
    /// use this channel so a relayed event does not repeat the originating action elsewhere.
    pub fn subscribe_local(&self) -> broadcast::Receiver<Event> {
        self.local_tx.subscribe()
    }
}

async fn relay_outbox(
    store: Arc<dyn Store>,
    tx: broadcast::WeakSender<Event>,
    origin: uuid::Uuid,
    ready: watch::Sender<bool>,
    published: Arc<std::sync::atomic::AtomicU64>,
    generation: Arc<std::sync::atomic::AtomicU64>,
    metrics: Option<Arc<crate::metrics::Metrics>>,
) {
    use crate::metrics::TickLoop::OutboxRelay;
    let failed = || {
        if let Some(m) = &metrics {
            m.tick_error(OutboxRelay);
        }
    };
    let mut cursor = None;
    let mut seen = HashSet::new();
    let mut connected_once = false;
    let mut announce_lag = false;
    let origin = origin.to_string();

    loop {
        if tx.upgrade().is_none() {
            return;
        }

        // Take the startup watermark before LISTEN. The immediate outbox poll below then
        // catches rows committed between this snapshot and the listener subscription.
        if cursor.is_none() {
            match store.outbox_start_cursor(RELAY_LOOKBACK).await {
                Ok(start) => {
                    cursor = Some(start.high_watermark);
                    seen.extend(start.recent);
                    ready.send_replace(true);
                }
                Err(error) => {
                    failed();
                    eprintln!("axl: event cursor read failed: {error}");
                    tokio::time::sleep(RELAY_POLL).await;
                    continue;
                }
            }
        }

        // `Ok(None)`: the store has no LISTEN at all (SQLite), so polling is the only way.
        let (mut listener, never_listens) = match store.outbox_listener().await {
            Ok(listener) => {
                let never = listener.is_none();
                (listener, never)
            }
            Err(error) => {
                failed();
                eprintln!("axl: event listener connect failed: {error}");
                announce_lag |= connected_once;
                (None, false)
            }
        };

        connected_once |= listener.is_some();
        if announce_lag && listener.is_some() {
            if let Some(sender) = tx.upgrade() {
                published.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = sender.send(Event::Lagged { dropped: 0 });
            }
            announce_lag = false;
        }

        let mut poll = tokio::time::interval(relay_poll_every(listener.is_some()));
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The first interval tick is immediate; the outbox is also checked after LISTEN is
        // established, closing the race between the high-watermark read and subscription.
        loop {
            let disconnected = tokio::select! {
                _ = poll.tick() => false,
                result = async {
                    match listener.as_mut() {
                        Some(listener) => listener.recv().await.map(|_| ()),
                        None => std::future::pending().await,
                    }
                }, if listener.is_some() => result.is_err(),
            };
            if disconnected {
                eprintln!("axl: event listener disconnected; reconnecting");
                announce_lag = connected_once;
                break;
            }
            let polled = {
                let _timer = metrics.as_ref().map(|m| m.tick_timer(OutboxRelay));
                poll_outbox(
                    &*store,
                    &tx,
                    &origin,
                    &published,
                    &generation,
                    &mut cursor,
                    &mut seen,
                    relay_lookback(never_listens),
                )
                .await
            };
            match polled {
                // A full batch may leave a backlog that no NOTIFY will announce again
                // (after a reconnect): read on now rather than wait out the safety net.
                Ok(true) if listener.is_some() => poll.reset_immediately(),
                Ok(_) => {}
                Err(error) => {
                    failed();
                    eprintln!("axl: event outbox poll failed: {error}");
                    // Retry at the fast pace rather than wait out the LISTEN safety net.
                    poll.reset_after(RELAY_POLL);
                }
            }
            if tx.upgrade().is_none() {
                return;
            }
            if listener.is_none() {
                // Keep polling SQLite and provide a paced retry when Postgres LISTEN is
                // temporarily unavailable. The interval's first tick is immediate, so
                // delay here before the outer loop tries to reconnect.
                tokio::time::sleep(idle_poll(never_listens)).await;
                break;
            }
        }
    }
}

/// How often the relay polls the outbox: [`RELAY_LISTEN_POLL`] while a LISTEN listener is
/// connected (only PostgreSQL has one), [`RELAY_POLL`] otherwise.
fn relay_poll_every(listening: bool) -> Duration {
    if listening {
        RELAY_LISTEN_POLL
    } else {
        RELAY_POLL
    }
}

/// The pause between polls without a listener: [`NO_LISTEN_POLL`] on a store that never
/// listens (SQLite), [`RELAY_POLL`] while a PostgreSQL LISTEN is down (a database outage
/// should not turn every replica into a fast poller).
fn idle_poll(never_listens: bool) -> Duration {
    if never_listens {
        NO_LISTEN_POLL
    } else {
        RELAY_POLL
    }
}

/// How far behind the cursor each poll reads again. PostgreSQL can commit a lower `seq`
/// after a higher one (concurrent writers), so it rereads [`RELAY_LOOKBACK`] rows; SQLite
/// has one writer at a time and the outbox row is its own statement, so rows commit in
/// `seq` order and nothing behind the cursor can appear: it rereads none, which keeps its
/// fast poll cheap.
fn relay_lookback(never_listens: bool) -> i64 {
    if never_listens { 0 } else { RELAY_LOOKBACK }
}

/// Relays the outbox rows after the cursor; `true` when the read filled a whole batch, so more
/// may be waiting.
#[allow(clippy::too_many_arguments)]
async fn poll_outbox(
    store: &dyn Store,
    tx: &broadcast::WeakSender<Event>,
    origin: &str,
    published: &std::sync::atomic::AtomicU64,
    generation: &std::sync::atomic::AtomicU64,
    cursor: &mut Option<i64>,
    seen: &mut HashSet<i64>,
    lookback: i64,
) -> StoreResult<bool> {
    let high = cursor.unwrap_or(0);
    let after = high.saturating_sub(lookback);
    let rows = store.relay_outbox_since(after, RELAY_BATCH).await?;
    let full = rows.len() >= RELAY_BATCH as usize;
    for row in rows {
        *cursor = Some(cursor.unwrap_or(0).max(row.seq));
        if !seen.insert(row.seq) {
            continue;
        }
        let row_origin = row
            .payload
            .get(OUTBOX_ORIGIN)
            .and_then(serde_json::Value::as_str);
        if row_origin == Some(origin) {
            continue;
        }
        match Event::from_outbox(&row.kind, row.payload) {
            Ok(event) => {
                if let Some(sender) = tx.upgrade() {
                    published.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let _ = sender.send(event);
                } else {
                    return Ok(false);
                }
            }
            Err(error) => eprintln!("axl: skipped malformed outbox event {}: {error}", row.seq),
        }
    }
    let min_seen = cursor.unwrap_or(0).saturating_sub(RELAY_LOOKBACK);
    seen.retain(|seq| *seq >= min_seen);
    Ok(full)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_polls_fast_without_listen_and_slowly_with_it() {
        assert_eq!(relay_poll_every(false), Duration::from_millis(1500));
        assert_eq!(relay_poll_every(true), Duration::from_secs(30));
        // SQLite never has a listener: its relay polls every 250 ms and rereads nothing;
        // Postgres with LISTEN down keeps 1.5 s and its lookback.
        assert_eq!(idle_poll(true), Duration::from_millis(250));
        assert_eq!(idle_poll(false), Duration::from_millis(1500));
        assert_eq!(relay_lookback(true), 0);
        assert_eq!(relay_lookback(false), RELAY_LOOKBACK);
    }

    #[test]
    fn unknown_task_changed_kind_decodes() {
        let event = Event::TaskChanged {
            id: TaskId::new(),
            project_id: ProjectId::new(),
            status: TaskStatus::Open,
            kind: TaskEventKind::Created,
            audience: None,
        };
        let mut payload = serde_json::to_value(&event).unwrap();
        payload["kind"] = "from_the_future".into();
        let back = Event::from_outbox("TaskChanged", payload).unwrap();
        let Event::TaskChanged { kind, .. } = back else {
            panic!("{back:?}");
        };
        assert_eq!(kind, TaskEventKind::Unknown("from_the_future"));
        assert_eq!(
            serde_json::to_value(kind).unwrap(),
            serde_json::json!("from_the_future")
        );
    }

    #[test]
    fn engine_activity_round_trips_and_has_no_project() {
        let e = Event::EngineActivity {
            enqueued: 2,
            finished: 1,
            failed: 1,
        };
        let back = Event::from_outbox("EngineActivity", serde_json::to_value(&e).unwrap()).unwrap();
        assert_eq!(back, e);
        assert_eq!(e.project_id(), None);
        assert_eq!(e.name(), "EngineActivity");
    }

    #[test]
    fn events_serialise_as_their_fields_and_round_trip() {
        let agent = AgentId::new();
        let e = Event::MessageCreated {
            id: MessageId::new(),
            to: Address::Agent(agent),
            project_id: None,
        };
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(
            v["to"],
            serde_json::json!({"kind": "agent", "id": agent.to_string()})
        );
        assert_eq!(serde_json::from_value::<Event>(v).unwrap(), e);

        let creator = AgentId::new();
        let extra = ProjectId::new();
        let t = Event::TaskChanged {
            id: TaskId::new(),
            project_id: ProjectId::new(),
            status: TaskStatus::Review,
            kind: TaskEventKind::ChildrenComplete,
            audience: Some(TaskAudience {
                owner_agent_id: Some(agent),
                creator_agent_id: Some(creator),
                extra_projects: vec![extra],
            }),
        };
        let v = serde_json::to_value(&t).unwrap();
        assert_eq!(v["status"], "review");
        assert_eq!(v["kind"], "children_complete");
        assert_eq!(
            v["audience"],
            serde_json::json!({
                "owner_agent_id": agent,
                "creator_agent_id": creator,
                "extra_projects": [extra],
            })
        );
        assert_eq!(serde_json::from_value::<Event>(v).unwrap(), t);
        assert!(matches!(
            serde_json::from_str::<Event>(&t.into_sse_data()).unwrap(),
            Event::TaskChanged { audience: None, .. }
        ));
        assert_eq!(
            serde_json::to_value(Address::Human).unwrap(),
            serde_json::json!({"kind": "human"})
        );
    }

    #[test]
    fn task_changes_from_older_outbox_rows_still_deserialise() {
        let id = TaskId::new();
        let project_id = ProjectId::new();
        let legacy = serde_json::json!({
            "id": id, "project_id": project_id, "status": "open", "kind": "created",
        });
        assert_eq!(
            serde_json::from_value::<Event>(legacy).unwrap(),
            Event::TaskChanged {
                id,
                project_id,
                status: TaskStatus::Open,
                kind: TaskEventKind::Created,
                audience: None,
            }
        );
    }

    #[test]
    fn every_outbox_kind_round_trips_to_its_event_variant() {
        let session = SessionId::new();
        let task = TaskId::new();
        let project = ProjectId::new();
        let events = [
            Event::MessageCreated {
                id: MessageId::new(),
                to: Address::Human,
                project_id: Some(project),
            },
            Event::TaskChanged {
                id: task,
                project_id: project,
                status: TaskStatus::Review,
                kind: TaskEventKind::ChildrenComplete,
                audience: None,
            },
            Event::HumanArchived {
                archived: vec![MessageId::new()],
            },
            Event::EnrollmentChanged {
                id: EnrollmentId::new(),
                status: EnrollmentStatus::Approved,
            },
            Event::WakeRequested {
                session,
                task: Some(task),
                trigger: WakeTrigger::HumanPost,
                text: "wake".into(),
                steer_ok: true,
                id: Some("wake-1".into()),
                model: None,
            },
            Event::AutonomyWakeRequested {
                session,
                task: Some(task),
                trigger: WakeTrigger::AutonomyPickup,
                text: "autonomy".into(),
                steer_ok: false,
                id: Some("wake-2".into()),
                model: None,
            },
            Event::WakeCancelled {
                session,
                id: "wake-3".into(),
            },
            Event::WakeResult {
                session,
                task: Some(task),
                outcome: WakeOutcome::Delivered,
            },
            Event::RequestCreated {
                request: task,
                project_id: project,
                state: RequestState::Queued,
            },
            Event::RequestDecided {
                request: task,
                project_id: project,
                approved: true,
            },
            Event::ProjectMerged {
                from: ProjectId::new(),
                into: project,
            },
            Event::DeliveryHealthChanged {
                scope: "token".into(),
                state: "ok".into(),
            },
            Event::HandoffChanged {
                session,
                handoff: HandoffId::new(),
                project_id: project,
                state: HandoffState::Requested,
            },
            Event::ResetRequested {
                session,
                handoff: HandoffId::new(),
                driver: PaneDriver::Tmux,
                expect: None,
                id: "reset-1".into(),
            },
            Event::settings_changed(SettingScope::User, "work.autonomy"),
            Event::EngineNudge {
                repo: "acme/service".into(),
            },
            Event::WakeSettled {
                session,
                ended_at: time::macros::datetime!(2026-12-10 12:00 UTC),
            },
            Event::ProjectsChanged { changed: 3 },
            Event::QueueRanked {
                ranked: TaskId::new(),
            },
            Event::FleetHint {
                fleet_hint: "run_cancel".into(),
                node: None,
                run: Some(crate::domain::FleetRunId::new()),
                task: None,
                drain: None,
            },
            Event::AutonomyStatusChanged {
                snapshot_at: time::macros::datetime!(2026-12-10 12:00 UTC),
            },
        ];

        for event in events {
            let kind = event.name();
            let payload = serde_json::to_value(&event).unwrap();
            assert_eq!(Event::from_outbox(kind, payload).unwrap(), event, "{kind}");
        }
    }

    #[test]
    fn wake_and_request_events_round_trip_as_themselves() {
        let events = [
            Event::WakeRequested {
                session: SessionId::new(),
                task: Some(TaskId::new()),
                trigger: WakeTrigger::HumanPost,
                text: "[axl from human] hello".into(),
                steer_ok: true,
                id: Some("wake-1".into()),
                model: None,
            },
            Event::WakeRequested {
                session: SessionId::new(),
                task: None,
                trigger: WakeTrigger::Queue,
                text: String::new(),
                steer_ok: false,
                id: None,
                model: None,
            },
            Event::WakeResult {
                session: SessionId::new(),
                task: None,
                outcome: WakeOutcome::Delivered,
            },
            Event::RequestCreated {
                request: TaskId::new(),
                project_id: ProjectId::new(),
                state: RequestState::AwaitingHuman,
            },
            Event::RequestDecided {
                request: TaskId::new(),
                project_id: ProjectId::new(),
                approved: true,
            },
        ];
        for e in events {
            let v = serde_json::to_value(&e).unwrap();
            assert_eq!(serde_json::from_value::<Event>(v).unwrap(), e);
        }
        // Event payloads intentionally serialize as fields only; the variant name is
        // carried separately by the outbox kind and the SSE event name.
        let autonomy = Event::AutonomyWakeRequested {
            session: SessionId::new(),
            task: Some(TaskId::new()),
            trigger: WakeTrigger::AutonomyPickup,
            text: "autonomy".into(),
            steer_ok: false,
            id: Some("wake-2".into()),
            model: None,
        };
        assert_eq!(autonomy.name(), "AutonomyWakeRequested");
        assert_eq!(serde_json::to_value(autonomy).unwrap()["text"], "autonomy");
        let v = serde_json::to_value(Event::RequestCreated {
            request: TaskId::new(),
            project_id: ProjectId::new(),
            state: RequestState::Queued,
        })
        .unwrap();
        assert_eq!(v["state"], "queued");
    }

    #[test]
    fn settings_changes_round_trip_and_name_their_project() {
        let project = ProjectId::new();
        for (scope, project_id) in [
            (SettingScope::User, None),
            (SettingScope::Project(project), Some(project)),
        ] {
            let e = Event::settings_changed(scope, "work.autonomy");
            assert_eq!(e.name(), "SettingsChanged");
            assert_eq!(e.project_id(), project_id);
            let v = serde_json::to_value(&e).unwrap();
            assert_eq!(
                v,
                serde_json::json!({"scope": scope.db_key(), "key": "work.autonomy"})
            );
            assert_eq!(serde_json::from_value::<Event>(v).unwrap(), e);
            assert_eq!(
                serde_json::from_str::<Event>(&e.clone().into_sse_data()).unwrap(),
                e
            );
        }
        // The variant before it with a `scope` field still reads as itself.
        let health = Event::DeliveryHealthChanged {
            scope: "token".into(),
            state: "ok".into(),
        };
        let v = serde_json::to_value(&health).unwrap();
        assert_eq!(serde_json::from_value::<Event>(v).unwrap(), health);
    }

    #[test]
    fn wake_and_request_events_have_names_and_projects() {
        let project = ProjectId::new();
        let wake = Event::WakeRequested {
            session: SessionId::new(),
            task: None,
            trigger: WakeTrigger::PeerPost,
            text: "x".into(),
            steer_ok: false,
            id: None,
            model: None,
        };
        assert_eq!(wake.name(), "WakeRequested");
        assert_eq!(wake.project_id(), None);
        let autonomy = Event::AutonomyWakeRequested {
            session: SessionId::new(),
            task: None,
            trigger: WakeTrigger::AutonomyResume,
            text: "autonomy".into(),
            steer_ok: false,
            id: Some("wake-3".into()),
            model: None,
        };
        assert_eq!(autonomy.name(), "AutonomyWakeRequested");
        assert_eq!(autonomy.project_id(), None);
        let result = Event::WakeResult {
            session: SessionId::new(),
            task: None,
            outcome: WakeOutcome::Failed,
        };
        assert_eq!(result.name(), "WakeResult");
        assert_eq!(result.project_id(), None);
        let created = Event::RequestCreated {
            request: TaskId::new(),
            project_id: project,
            state: RequestState::Routed,
        };
        assert_eq!(created.name(), "RequestCreated");
        assert_eq!(created.project_id(), Some(project));
        let decided = Event::RequestDecided {
            request: TaskId::new(),
            project_id: project,
            approved: false,
        };
        assert_eq!(decided.name(), "RequestDecided");
        assert_eq!(decided.project_id(), Some(project));
    }
}
