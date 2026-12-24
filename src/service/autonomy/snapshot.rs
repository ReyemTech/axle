//! Autonomy's published status snapshot: compute in the background, read on every request.
//!
//! The worker side (the autonomy pass, [`AutonomyService::run_ticker`], and the event
//! subscriber, [`AutonomyService::run_publisher`]) computes one [`StatusSnapshot`] with the
//! batched `status_on` evaluation and publishes it: in memory for this process, and as one
//! row per scope (`autonomy_snapshots`) for a process that never runs the pass. The web UI's
//! board, counters and Needs you read it ([`AutonomyService::current_snapshot`]) and make no
//! autonomy store call while it is current.
//!
//! A read falls back, in order: the in-memory snapshot while it is younger than
//! [`SNAPSHOT_STALE`] and no owner action has changed things since; the stored row on the
//! same terms; and last a computation of its own, single flight, which it publishes. An
//! owner action through the web UI ([`AutonomyService::begin_change`]) makes reads compute
//! while it runs and invalidates what was published before it, and the UI publishes again
//! right after it, so a click never shows the state from before it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use time::{Duration, OffsetDateTime};

use crate::domain::{AgentId, Priority, ProjectId, TaskId};
use crate::events::{Event, EventBus};
use crate::http::Shutdown;
use crate::service::settings;
use crate::store::{AutonomySnapshotRow, StoreResult};

use super::rules::{self, Mode};
use super::summary::State;
use super::{AutonomyService, Nudging};

/// A published snapshot older than this is not served: two autonomy passes
/// ([`rules::AUTONOMY_TICK`]) went by without one.
pub const SNAPSHOT_STALE: Duration = Duration::seconds(60);
/// The UI says when a snapshot it shows was computed ("as of 10:12:04") once it is older
/// than this.
pub const SHOW_AS_OF: Duration = Duration::seconds(45);
/// How long the event subscriber waits after an autonomy-relevant event before it
/// recomputes, so a burst of events costs one computation.
pub const DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(1500);
/// In a process that does not publish (the worker runs elsewhere), how long a snapshot read
/// from the stored row is served before the row is read again.
pub const ROW_RECHECK: Duration = Duration::seconds(5);

/// What the board, the counters and Needs you show of autonomy, computed at `computed_at`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatusSnapshot {
    #[serde(with = "time::serde::rfc3339")]
    pub computed_at: OffsetDateTime,
    /// Each project whose autonomy is on, in `status_on` order.
    pub projects: Vec<ProjectChip>,
    /// Each task autonomy is resuming, with the nudge it reached (under its home project's
    /// threshold).
    pub nudges: Vec<TaskNudge>,
    /// Planning and claimed tasks flagged after `work.autonomy_max_nudges` nudges without
    /// progress (`AutonomyService::stopped_planning`; the name is kept for stored snapshots).
    pub stopped_planning: Vec<StoppedPlanning>,
    /// Projects whose open tasks no agent is being offered, with why (Needs you's "N tasks
    /// waiting on agents"). Absent from a snapshot an older release stored.
    #[serde(default)]
    pub waiting: Vec<WaitingOnAgents>,
}

/// A project's open tasks that a hold keeps from every agent ([`super::Waiting`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaitingOnAgents {
    pub project: ProjectId,
    pub count: u32,
    pub reason: String,
    #[serde(with = "time::serde::rfc3339")]
    pub since: OffsetDateTime,
}

/// One project with autonomy on: its board chip in words and whether it is held.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectChip {
    pub project: ProjectId,
    /// "Autonomy: pick up · Claude 5h 62%", "Autonomy held · quiet hours".
    pub chip: String,
    pub held: bool,
}

/// A task autonomy is resuming: nudge `nudge` of `of` went out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskNudge {
    pub task: TaskId,
    pub nudge: u32,
    pub of: u32,
}

/// A planning task autonomy stopped nudging, with what its No progress card shows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoppedPlanning {
    pub task: TaskId,
    pub title: String,
    pub project: ProjectId,
    pub owner_agent: Option<AgentId>,
    pub priority: Priority,
    pub nudge: u32,
    #[serde(with = "time::serde::rfc3339::option")]
    pub next_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
}

impl StatusSnapshot {
    /// The nudge counts by task.
    pub fn nudge_map(&self) -> HashMap<TaskId, (u32, u32)> {
        self.nudges
            .iter()
            .map(|n| (n.task, (n.nudge, n.of)))
            .collect()
    }

    /// `project`'s chip, when its autonomy is on.
    pub fn project(&self, project: ProjectId) -> Option<&ProjectChip> {
        self.projects.iter().find(|c| c.project == project)
    }

    /// How old it is at `now`.
    pub fn age(&self, now: OffsetDateTime) -> Duration {
        now - self.computed_at
    }

    /// Whether it says the same as `other`, whenever each was computed.
    pub fn same_as(&self, other: &StatusSnapshot) -> bool {
        self.projects == other.projects
            && self.nudges == other.nudges
            && self.stopped_planning == other.stopped_planning
            && self.waiting == other.waiting
    }

    /// Whether it may still be served at `now`.
    pub fn fresh(&self, now: OffsetDateTime) -> bool {
        self.age(now) <= SNAPSHOT_STALE
    }
}

/// The snapshot this process serves, with what it was valid for.
struct Held {
    snap: Arc<StatusSnapshot>,
    /// `SnapshotHub::generation` when it was computed or read.
    generation: u64,
    /// When this process computed it or read it from the store (server clock).
    loaded_at: OffsetDateTime,
}

/// The in-memory side of the snapshot, on [`AutonomyService`].
pub(super) struct SnapshotHub {
    latest: Mutex<Option<Held>>,
    /// Bumped when an owner action starts and when it ends: what was published before it is
    /// no longer served.
    generation: AtomicU64,
    /// Owner actions running now: reads compute meanwhile.
    changing: AtomicUsize,
    /// When the last owner action ended: a stored row computed before it is not served.
    invalidated_at: Mutex<OffsetDateTime>,
    /// One computation at a time; a read that waited on it serves its result.
    flight: tokio::sync::Mutex<()>,
    /// This process runs the worker side (the pass and its publishes).
    publishing: AtomicBool,
}

impl Default for SnapshotHub {
    fn default() -> Self {
        Self {
            latest: Mutex::new(None),
            generation: AtomicU64::new(0),
            changing: AtomicUsize::new(0),
            invalidated_at: Mutex::new(OffsetDateTime::UNIX_EPOCH),
            flight: tokio::sync::Mutex::new(()),
            publishing: AtomicBool::new(false),
        }
    }
}

/// An owner action in progress ([`AutonomyService::begin_change`]); dropping it ends it.
pub struct ChangeGuard {
    service: Arc<AutonomyService>,
}

impl Drop for ChangeGuard {
    fn drop(&mut self) {
        let hub = &self.service.hub;
        *hub.invalidated_at.lock().expect("snapshot lock") = self.service.clock.now();
        hub.generation.fetch_add(1, Ordering::SeqCst);
        hub.changing.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Events after which the snapshot may say something else: task status and claims, wakes
/// going out and turns ending, settings, projects merged or hidden. Session presence
/// publishes no event; the pass's own publish picks it up.
fn relevant(event: &Event) -> bool {
    matches!(
        event,
        Event::TaskChanged { .. }
            | Event::SettingsChanged { .. }
            | Event::WakeRequested { .. }
            | Event::AutonomyWakeRequested { .. }
            | Event::WakeCancelled { .. }
            | Event::WakeResult { .. }
            | Event::WakeSettled { .. }
            | Event::ProjectMerged { .. }
            | Event::ProjectsChanged { .. }
            | Event::Lagged { .. }
    )
}

impl AutonomyService {
    /// Computes the snapshot now: one batched `status_on` evaluation, with the nudge counts
    /// and stopped planning tasks derived from it.
    pub async fn compute_snapshot(&self) -> StoreResult<StatusSnapshot> {
        let computed_at = self.clock.now();
        let all = settings::all_effective(&*self.store).await?;
        let on = self.status_on_with(&all).await?;
        let mut projects = Vec::with_capacity(on.len());
        let mut nudges = Vec::new();
        let mut planning: Vec<(Nudging, u32, u32)> = Vec::new();
        let mut waiting = Vec::new();
        for s in on {
            if let Some(w) = &s.waiting {
                waiting.push(WaitingOnAgents {
                    project: s.project,
                    count: w.count,
                    reason: w.reason.clone(),
                    since: w.since,
                });
            }
            let held = s.state() == State::Held;
            if let Some(chip) = s.chip() {
                projects.push(ProjectChip {
                    project: s.project,
                    chip,
                    held,
                });
            }
            let a = all.get(Some(s.project)).autonomy();
            if !Mode::parse(a.mode).resumes() {
                continue;
            }
            for n in s.nudging {
                nudges.push(TaskNudge {
                    task: n.task.id,
                    nudge: n.nudge,
                    of: n.of,
                });
                if super::flaggable(&n.task) && n.task.project_id == s.project {
                    planning.push((n, a.idle_minutes, a.max_nudges));
                }
            }
        }
        let stopped_planning = self
            .stopped_of(planning)
            .await?
            .into_iter()
            .map(|n| StoppedPlanning {
                task: n.task.id,
                title: n.task.title,
                project: n.task.project_id,
                owner_agent: n.task.owner_agent_id,
                priority: n.task.priority,
                nudge: n.nudge,
                next_at: n.next_at,
                updated_at: n.task.updated_at,
            })
            .collect();
        Ok(StatusSnapshot {
            computed_at,
            projects,
            nudges,
            stopped_planning,
            waiting,
        })
    }

    /// Computes the snapshot and publishes it: in memory, then to the store for processes
    /// that do not compute it. A failed store write is logged; the in-memory snapshot
    /// stands. When it says something new, `AutonomyStatusChanged` goes out on the bus, so
    /// open pages re-read what they show of it.
    /// Timed in `axl_tick_seconds{loop="autonomy_snapshot"}` once the flight lock is held;
    /// a failure counts in `axl_tick_errors_total`.
    pub async fn publish(&self) -> StoreResult<Arc<StatusSnapshot>> {
        let _flight = self.hub.flight.lock().await;
        self.metrics
            .timed_tick(
                crate::metrics::TickLoop::AutonomySnapshot,
                self.publish_locked(),
            )
            .await
    }

    /// `publish`, under the flight lock.
    async fn publish_locked(&self) -> StoreResult<Arc<StatusSnapshot>> {
        let generation = self.hub.generation.load(Ordering::SeqCst);
        let snap = Arc::new(self.compute_snapshot().await?);
        let held = self
            .hub
            .latest
            .lock()
            .expect("snapshot lock")
            .as_ref()
            .map(|h| h.snap.clone());
        // What was last shown: the snapshot held here, else (this process's first publish)
        // the stored one, which another process may have served.
        let before = match held {
            Some(h) => Some(h),
            None => match self.store.autonomy_snapshot().await {
                Ok(row) => row
                    .and_then(|r| serde_json::from_str::<StatusSnapshot>(&r.payload).ok())
                    .map(Arc::new),
                Err(e) => {
                    eprintln!("axl: autonomy snapshot not read: {e}");
                    None
                }
            },
        };
        self.keep(&snap, generation);
        let row = AutonomySnapshotRow {
            computed_at: snap.computed_at,
            payload: serde_json::to_string(&*snap).expect("a snapshot serialises"),
        };
        match self.store.put_autonomy_snapshot(&row).await {
            Ok(true) => {}
            // Another process stored one computed later: serve that one, announce nothing.
            Ok(false) => return Ok(self.stored().await?.unwrap_or(snap)),
            Err(e) => {
                // The in-memory snapshot stands, but other processes keep the old one.
                self.metrics
                    .tick_error(crate::metrics::TickLoop::AutonomySnapshot);
                eprintln!("axl: autonomy snapshot not stored: {e}");
            }
        }
        // With nothing shown before (no snapshot held or stored), nobody is told.
        if let Some(bus) = &self.events
            && before.is_some_and(|b| !b.same_as(&snap))
        {
            bus.emit(Event::AutonomyStatusChanged {
                snapshot_at: snap.computed_at,
            })
            .await;
        }
        Ok(snap)
    }

    /// Keeps `snap` (valid for `generation`) as the one this process serves, unless the one
    /// held is newer; returns the one held after. Either way the held one counts as loaded
    /// now (`ROW_RECHECK`).
    fn keep(&self, snap: &Arc<StatusSnapshot>, generation: u64) -> Arc<StatusSnapshot> {
        let now = self.clock.now();
        let mut latest = self.hub.latest.lock().expect("snapshot lock");
        match latest.as_mut() {
            Some(h) if (h.generation, h.snap.computed_at) > (generation, snap.computed_at) => {
                h.loaded_at = now;
                h.snap.clone()
            }
            _ => {
                *latest = Some(Held {
                    snap: snap.clone(),
                    generation,
                    loaded_at: now,
                });
                snap.clone()
            }
        }
    }

    /// The in-memory snapshot, while it may be served: no owner action since, fresh, and,
    /// in a process that does not publish, read from the store within [`ROW_RECHECK`].
    fn served(&self) -> Option<Arc<StatusSnapshot>> {
        let now = self.clock.now();
        let generation = self.hub.generation.load(Ordering::SeqCst);
        let publishing = self.hub.publishing.load(Ordering::SeqCst);
        let latest = self.hub.latest.lock().expect("snapshot lock");
        let h = latest.as_ref()?;
        let ok = h.generation == generation
            && h.snap.fresh(now)
            && (publishing || now - h.loaded_at < ROW_RECHECK);
        ok.then(|| h.snap.clone())
    }

    /// The stored snapshot, while it may be served: fresh and computed after the last owner
    /// action. Kept in memory when it is.
    async fn stored(&self) -> StoreResult<Option<Arc<StatusSnapshot>>> {
        let generation = self.hub.generation.load(Ordering::SeqCst);
        let Some(row) = self.store.autonomy_snapshot().await? else {
            return Ok(None);
        };
        let after = *self.hub.invalidated_at.lock().expect("snapshot lock");
        if row.computed_at < after || self.clock.now() - row.computed_at > SNAPSHOT_STALE {
            return Ok(None);
        }
        // An owner action that started or ended while the row was read: it may predate it.
        if self.hub.changing.load(Ordering::SeqCst) > 0
            || self.hub.generation.load(Ordering::SeqCst) != generation
        {
            return Ok(None);
        }
        let snap: StatusSnapshot = match serde_json::from_str(&row.payload) {
            Ok(s) => s,
            // Written by another version: compute instead.
            Err(_) => return Ok(None),
        };
        Ok(Some(self.keep(&Arc::new(snap), generation)))
    }

    /// The snapshot the UI shows: the in-memory one while it is current, else the stored
    /// row while it is, else one computed now (single flight) and published. While an owner
    /// action runs, every read computes its own.
    pub async fn current_snapshot(&self) -> StoreResult<Arc<StatusSnapshot>> {
        if self.hub.changing.load(Ordering::SeqCst) > 0 {
            return Ok(Arc::new(self.compute_snapshot().await?));
        }
        if let Some(snap) = self.served() {
            return Ok(snap);
        }
        if let Some(snap) = self.stored().await? {
            return Ok(snap);
        }
        let _flight = self.hub.flight.lock().await;
        // An owner action began meanwhile: read live, as above.
        if self.hub.changing.load(Ordering::SeqCst) > 0 {
            return Ok(Arc::new(self.compute_snapshot().await?));
        }
        // Published while this read waited.
        if let Some(snap) = self.served() {
            return Ok(snap);
        }
        self.publish_locked().await
    }

    /// Starts an owner action that may change autonomy (a setting, the wake-up pause, the
    /// kill switch, a task action): until the guard drops, reads compute their own, and
    /// what was published before it is not served after. Publish once it ends.
    pub fn begin_change(self: &Arc<Self>) -> ChangeGuard {
        self.hub.changing.fetch_add(1, Ordering::SeqCst);
        self.hub.generation.fetch_add(1, Ordering::SeqCst);
        ChangeGuard {
            service: self.clone(),
        }
    }

    /// Runs `action` as one owner action ([`Self::begin_change`]) and publishes the snapshot
    /// again once it is done, before returning, so the answer after it never shows the state
    /// from before it. Every UI POST runs under it; so will each operator API write.
    pub async fn changing<F: std::future::Future>(self: &Arc<Self>, action: F) -> F::Output {
        let change = self.begin_change();
        let out = action.await;
        drop(change);
        if let Err(e) = self.publish().await {
            eprintln!("axl: autonomy snapshot failed after an action: {e}");
        }
        out
    }

    /// `AutonomyStatusChanged` for a snapshot computed at `at` arrived (from this process or,
    /// relayed, from the worker's): a held snapshot computed before it is read from the
    /// store again on the next read instead of served.
    pub fn seen_published(&self, at: OffsetDateTime) {
        let mut latest = self.hub.latest.lock().expect("snapshot lock");
        if let Some(h) = latest.as_mut()
            && h.snap.computed_at < at
        {
            h.loaded_at = OffsetDateTime::UNIX_EPOCH;
            // A process that publishes serves its own until stale: drop it there too.
            if self.hub.publishing.load(Ordering::SeqCst) {
                *latest = None;
            }
        }
    }

    /// Marks this process as the one that publishes (the pass runs here), or not.
    pub(super) fn set_publishing(&self, on: bool) {
        self.hub.publishing.store(on, Ordering::SeqCst);
    }

    /// Recomputes and publishes the snapshot [`DEBOUNCE`] after an autonomy-relevant event
    /// on `bus` (once per burst), until `shutdown` fires. The worker side runs it beside
    /// the pass.
    pub async fn run_publisher(self: Arc<Self>, bus: EventBus, shutdown: Shutdown) {
        use tokio::sync::broadcast::error::{RecvError, TryRecvError};
        let mut rx = bus.subscribe();
        loop {
            let next = tokio::select! {
                next = rx.recv() => next,
                () = shutdown.wait() => return,
            };
            match next {
                Ok(e) if relevant(&e) => {}
                Ok(_) => continue,
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => return,
            }
            tokio::select! {
                () = tokio::time::sleep(DEBOUNCE) => {}
                () = shutdown.wait() => return,
            }
            // The rest of the burst: this computation covers it.
            loop {
                match rx.try_recv() {
                    Ok(_) | Err(TryRecvError::Lagged(_)) => {}
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Closed) => return,
                }
            }
            if let Err(e) = self.publish().await {
                eprintln!("axl: autonomy snapshot failed: {e}");
            }
        }
    }
}

/// `rules::AUTONOMY_TICK` twice is [`SNAPSHOT_STALE`].
const _: () = assert!(rules::AUTONOMY_TICK.whole_seconds() * 2 == SNAPSHOT_STALE.whole_seconds());
