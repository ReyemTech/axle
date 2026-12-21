//! Session handoff (docs/superpowers/specs/2026-12-01-session-handoff-design.md): Axle asks a
//! session to write a handoff at a safe point, resets it (a pane driver, or the human typing
//! `/clear`), and continues in the fresh session.
//!
//! `HandoffService` drives one `session_handoffs` row per handoff through its states
//! (`requested → composing → saved → resetting | awaiting_clear → consumed`, or `cancelled` /
//! `expired`); the pure rules are in `rules`, the exact texts in `text`.

pub mod rules;
pub use crate::shared::handoff_text as text;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use time::{Duration, OffsetDateTime};

use crate::clock::Clock;
use crate::config::ServerConfig;
use crate::domain::{
    HandoffBy, HandoffId, HandoffOrigin, HandoffState, HandoffTrigger, PaneDriver, ProjectId,
    ResetMode, Session, SessionId, TaskEventKind, TaskId, TaskStatus, TurnState, WakeChannel,
    WakeKind, WakeOutcome, WakeTrigger, short_id,
};
use crate::events::{Event, EventBus};
use crate::http::Shutdown;
use crate::service::identity::Resolved;
use crate::service::settings;
use crate::service::wake::{HELD, WakeService};
use crate::store::{
    AttemptQuery, CONSUMABLE, ContextReading, DelegationQuery, DelegationStatus, Handoff,
    HandoffChange, HandoffQuery, NewHandoff, RekeyMatch, RuntimeReport, SessionRuntime, Store,
    StoreResult, TaskFilter,
};

use rules::{Mode, SafeInput};

/// Why a handoff was not requested.
#[derive(Debug, Clone, PartialEq)]
pub enum RequestError {
    /// The session is unknown or has not heartbeated within the presence window.
    NotLive,
    /// A headless run: nobody continues it.
    Headless,
    /// The harness (or the session) cannot start a fresh session from a handoff.
    Unsupported(&'static str),
    /// `handoff.enabled` is off (automatic triggers only).
    Disabled,
    /// The session already has a live handoff.
    AlreadyLive(Box<Handoff>),
}

impl RequestError {
    /// The refusal in words, for whoever asked.
    pub fn message(&self) -> String {
        match self {
            Self::NotLive => "That session is not live.".to_string(),
            Self::Headless => "That session is a headless run.".to_string(),
            Self::Unsupported(why) => (*why).to_string(),
            Self::Disabled => "Session handoff is off for this project.".to_string(),
            Self::AlreadyLive(h) => format!(
                "That session already has a handoff ({}).",
                h.state.as_str().replace('_', " ")
            ),
        }
    }
}

/// Why a save was refused.
#[derive(Debug, Clone, PartialEq)]
pub enum SaveError {
    /// No live handoff asked for one, and the agent gave no `reason` to start one.
    NotRequested,
    /// The session's handoff is already saved.
    AlreadySaved,
    /// A `context` start while `handoff.enabled` or `handoff.on_context` is off.
    Disabled,
    /// A `context` start with the last context reading below `CONTEXT_FLOOR` (the percent).
    ContextLow(f64),
    /// The session cannot start one (why, from the request's refusal).
    Unavailable(String),
    Empty,
    TooLong,
}

impl SaveError {
    pub fn message(&self) -> String {
        match self {
            Self::NotRequested => text::NOT_REQUESTED.to_string(),
            Self::AlreadySaved => "This session's handoff is already saved.".to_string(),
            Self::Disabled => text::CONTEXT_DISABLED.to_string(),
            Self::ContextLow(p) => text::context_low(*p),
            Self::Unavailable(why) => why.clone(),
            Self::Empty => "The handoff is empty.".to_string(),
            Self::TooLong => "The handoff is over 32 KiB; shorten it.".to_string(),
        }
    }
}

/// What a bridge reports about a pane reset (`POST /v1/handoff/reset`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResetReport {
    /// `/clear` was typed; the SessionStart hook confirms it.
    Sent,
    /// Nothing was typed: the pane did not verify or did not go idle.
    Refused,
    /// Typing failed.
    Failed,
    /// Not an outcome: the bridge asks, just before typing, whether the reset is still
    /// wanted (`true` while the handoff is resetting for this session).
    Ready,
}

/// Where a session runs, as its SessionStart hook saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Locator {
    pub driver: PaneDriver,
    pub pane_id: String,
}

/// What a SessionStart hook reports about the session that just started.
#[derive(Debug, Clone)]
pub struct StartReport<'a> {
    /// `startup`, `resume`, `clear` or `compact`.
    pub source: Option<&'a str>,
    /// The harness's own session id, hashed.
    pub harness_session: Option<&'a str>,
    pub harness_pid: Option<u32>,
    pub locator: Option<&'a Locator>,
    /// Whether the hook is sure which session it runs for, so a handoff may be consumed
    /// (a Codex thread not bound to this bridge is not).
    pub consume: bool,
}

impl Default for StartReport<'_> {
    fn default() -> Self {
        Self {
            source: None,
            harness_session: None,
            harness_pid: None,
            locator: None,
            consume: true,
        }
    }
}

pub struct HandoffService {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    wake: Arc<WakeService>,
    events: Option<EventBus>,
    /// Sessions heartbeating within this are live.
    presence_stale: Duration,
    /// Counts each move (`axl_handoff_transitions_total`).
    metrics: Arc<crate::metrics::Metrics>,
    /// Postgres only: a tick first asks `Store::handoff_tick_due` and skips its reads when
    /// there is nothing to look at (one query instead of three on an idle server). SQLite
    /// runs every tick in full, as it always has.
    idle_check: bool,
    /// The lifecycle policy (whether a trigger asks for a handoff).
    lifecycle: Arc<crate::service::lifecycle::Lifecycle>,
}

impl HandoffService {
    pub fn new(
        store: Arc<dyn Store>,
        clock: Arc<dyn Clock>,
        wake: Arc<WakeService>,
        cfg: &ServerConfig,
    ) -> Self {
        Self {
            store,
            clock,
            wake,
            events: None,
            presence_stale: cfg.presence_stale,
            metrics: Arc::new(crate::metrics::Metrics::new()),
            idle_check: matches!(cfg.backend, crate::config::Backend::Postgres(_)),
            lifecycle: Arc::default(),
        }
    }

    /// Decides whether a trigger asks for a handoff through `lifecycle`; the built-in
    /// policy by default.
    pub fn with_lifecycle(mut self, lifecycle: Arc<crate::service::lifecycle::Lifecycle>) -> Self {
        self.lifecycle = lifecycle;
        self
    }

    /// Whether the task-done trigger asks for a handoff (the policy's `handoff`).
    fn task_done_due(
        &self,
        project: crate::domain::ProjectId,
        settings: &crate::settings::HandoffSettings,
        mode: Mode,
        holds_other: bool,
    ) -> bool {
        use crate::service::lifecycle::{HandoffInput, TaskDoneInput};
        let input = TaskDoneInput::new(settings.enabled, settings.on_task_done, mode, holds_other);
        self.lifecycle
            .handoff(Some(project), &HandoffInput::TaskDone(&input))
    }

    /// Overrides whether a tick checks `Store::handoff_tick_due` first (on by default only
    /// with a Postgres backend).
    pub fn with_idle_check(mut self, on: bool) -> Self {
        self.idle_check = on;
        self
    }

    /// Counts transitions in `metrics` (a private registry otherwise).
    pub fn with_metrics(mut self, metrics: Arc<crate::metrics::Metrics>) -> Self {
        self.metrics = metrics;
        self
    }

    /// Publishes `HandoffChanged` on `bus`.
    pub fn with_events(mut self, bus: EventBus) -> Self {
        self.events = Some(bus);
        self
    }

    /// Requests a handoff of `session`. A human request on an idle session with a wake
    /// channel is asked at once (`composing`); otherwise the session is asked at its next
    /// Stop or safe point.
    pub async fn request(
        &self,
        session: SessionId,
        trigger: HandoffTrigger,
        by: HandoffBy,
        task: Option<TaskId>,
    ) -> StoreResult<Result<Handoff, RequestError>> {
        self.ask(session, trigger, by, task, None, None, None).await
    }

    /// [`Self::request`], with the new handoff's `detail`, and its `origin` when the agent
    /// started it itself. A context reading taken at or before `fresh_after` is not shown in
    /// the new handoff (it may predate a clear).
    #[allow(clippy::too_many_arguments)]
    async fn ask(
        &self,
        session: SessionId,
        trigger: HandoffTrigger,
        by: HandoffBy,
        task: Option<TaskId>,
        detail: Option<&str>,
        origin: Option<HandoffOrigin>,
        fresh_after: Option<OffsetDateTime>,
    ) -> StoreResult<Result<Handoff, RequestError>> {
        let now = self.clock.now();
        let Some(s) = self.store.get_session(session).await? else {
            return Ok(Err(RequestError::NotLive));
        };
        if s.last_heartbeat_at < now - self.presence_stale {
            return Ok(Err(RequestError::NotLive));
        }
        if s.run_id.is_some() {
            return Ok(Err(RequestError::Headless));
        }
        let Some(agent) = self.store.get_agent(s.agent_id).await? else {
            return Ok(Err(RequestError::NotLive));
        };
        if agent.harness == "opencode" {
            return Ok(Err(RequestError::Unsupported(
                "OpenCode cannot continue in a fresh session from a handoff yet.",
            )));
        }
        let Some(project) = agent.project_id else {
            return Ok(Err(RequestError::Unsupported(
                "The session has no project to keep the handoff in.",
            )));
        };
        if trigger != HandoffTrigger::Human
            && !settings::effective(&*self.store, Some(project))
                .await?
                .handoff()
                .enabled
        {
            return Ok(Err(RequestError::Disabled));
        }
        let context_percent = self
            .store
            .session_runtime(&[session])
            .await?
            .into_iter()
            .next()
            .and_then(|r| r.context)
            .filter(|c| fresh_after.is_none_or(|after| c.at > after))
            .map(|c| c.percent);
        let created = self
            .store
            .create_handoff(&NewHandoff {
                session,
                agent: agent.id,
                project,
                trigger,
                by,
                origin,
                task,
                context_percent,
                detail: detail.map(str::to_string),
                now,
            })
            .await?;
        let Some(h) = created else {
            return Ok(match self.store.live_handoff(session).await? {
                Some(live) => Err(RequestError::AlreadyLive(Box::new(live))),
                None => Err(RequestError::NotLive),
            });
        };
        self.emit(&h).await;
        let h = if trigger == HandoffTrigger::Human {
            self.try_compose_wake(h, &s, now).await?
        } else {
            h
        };
        Ok(Ok(h))
    }

    /// Cancels a live handoff, with why.
    pub async fn cancel(&self, id: HandoffId, why: &str) -> StoreResult<Option<Handoff>> {
        let now = self.clock.now();
        let out = self
            .transition(
                id,
                &HandoffState::LIVE,
                &HandoffChange {
                    detail: Some(why),
                    ..HandoffChange::to(HandoffState::Cancelled, now)
                },
            )
            .await?;
        if let Some(h) = &out {
            self.emit(h).await;
        }
        Ok(out)
    }

    /// The agent saves the handoff it was asked for (trimmed; at most `BODY_MAX` bytes).
    /// Answers how the session will be reset, which tells the agent what to say.
    pub async fn save(
        &self,
        session: SessionId,
        body: &str,
    ) -> StoreResult<Result<(Handoff, Mode), SaveError>> {
        self.save_as(session, body, None).await
    }

    /// [`Self::save`]; with no handoff live, `origin` starts one first (the agent's
    /// `reason`): `user` always, `context` only with `handoff.enabled` and
    /// `handoff.on_context` on and the last reading (if any) at or over `CONTEXT_FLOOR`.
    pub async fn save_as(
        &self,
        session: SessionId,
        body: &str,
        origin: Option<HandoffOrigin>,
    ) -> StoreResult<Result<(Handoff, Mode), SaveError>> {
        let body = body.trim();
        if body.is_empty() {
            return Ok(Err(SaveError::Empty));
        }
        if body.len() > rules::BODY_MAX {
            return Ok(Err(SaveError::TooLong));
        }
        let live = match self.store.live_handoff(session).await? {
            Some(live) => {
                self.mark_busy(session).await?;
                live
            }
            None => match origin {
                None => return Ok(Err(SaveError::NotRequested)),
                Some(o) => match self.start(session, o).await? {
                    Ok(h) => h,
                    Err(e) => return Ok(Err(e)),
                },
            },
        };
        if !matches!(
            live.state,
            HandoffState::Requested | HandoffState::Composing
        ) {
            return Ok(Err(SaveError::AlreadySaved));
        }
        let from = [HandoffState::Requested, HandoffState::Composing];
        let saved = self
            .transition(
                live.id,
                &from,
                &HandoffChange {
                    body: Some(body),
                    ..HandoffChange::to(HandoffState::Saved, self.clock.now())
                },
            )
            .await?;
        let Some(h) = saved else {
            return Ok(Err(SaveError::NotRequested));
        };
        self.emit(&h).await;
        Ok(Ok((h, self.reset_mode(session).await?)))
    }

    /// The save's tool call proves a turn is running: a store that missed its busy report is
    /// told now, so that report arriving late is no new turn after the save (`rules::outdated`).
    async fn mark_busy(&self, session: SessionId) -> StoreResult<()> {
        if let Some(s) = self.store.get_session(session).await?
            && s.turn_state != TurnState::Busy
        {
            self.wake.on_turn(session, TurnState::Busy).await?;
        }
        Ok(())
    }

    /// A handoff the agent starts itself, with `origin` (see [`Self::save_as`]): a `requested`
    /// row (trigger and requested_by `human`) its save moves on at once.
    async fn start(
        &self,
        session: SessionId,
        origin: HandoffOrigin,
    ) -> StoreResult<Result<Handoff, SaveError>> {
        if origin == HandoffOrigin::Context {
            let project = match self.store.get_session(session).await? {
                Some(s) => self
                    .store
                    .get_agent(s.agent_id)
                    .await?
                    .and_then(|a| a.project_id),
                None => None,
            };
            let hs = settings::effective(&*self.store, project).await?.handoff();
            if !hs.enabled || !hs.on_context {
                return Ok(Err(SaveError::Disabled));
            }
            if let Some(p) = self
                .runtime(session)
                .await?
                .and_then(|r| r.context)
                .map(|c| c.percent)
                .filter(|p| *p < rules::CONTEXT_FLOOR)
            {
                return Ok(Err(SaveError::ContextLow(p)));
            }
        }
        // Before the request, so the busy session gets no compose wake for it.
        self.mark_busy(session).await?;
        let asked = self
            .ask(
                session,
                HandoffTrigger::Human,
                HandoffBy::Human,
                None,
                None,
                Some(origin),
                None,
            )
            .await?;
        Ok(match asked {
            Ok(h) => Ok(h),
            // Raced by another request: the save goes into that one.
            Err(RequestError::AlreadyLive(h)) => Ok(*h),
            Err(e) => Err(SaveError::Unavailable(e.message())),
        })
    }

    /// A handoff the caller may read: `id` within its projects (or its agent's), else the
    /// newest consumed one of its agent.
    pub async fn read(&self, me: &Resolved, id: Option<HandoffId>) -> StoreResult<Option<Handoff>> {
        match id {
            Some(id) => Ok(self.store.get_handoff(id).await?.filter(|h| {
                h.agent_id == me.agent.id
                    || me.project.as_ref().is_some_and(|p| p.id == h.project_id)
            })),
            None => Ok(self
                .store
                .list_handoffs(&HandoffQuery {
                    agent: Some(me.agent.id),
                    states: vec![HandoffState::Consumed],
                    limit: 1,
                    ..HandoffQuery::default()
                })
                .await?
                .into_iter()
                .next()),
        }
    }

    /// The Stop hook of `session`: records its context reading and, when a handoff is
    /// requested, `deliverable` (the hook may block) and the session is at a safe point,
    /// moves it to `composing` and returns the compose text.
    pub async fn on_stop(
        &self,
        session: SessionId,
        deliverable: bool,
        reading: Option<ContextReading>,
    ) -> StoreResult<Option<(HandoffId, String)>> {
        let now = self.clock.now();
        if let Some(r) = &reading {
            self.store
                .record_runtime(&RuntimeReport {
                    context: Some(r.clone()),
                    ..RuntimeReport::empty(session, now)
                })
                .await?;
            self.context_trigger(session, r, now).await?;
        }
        if !deliverable {
            return Ok(None);
        }
        let Some(h) = self.store.live_handoff(session).await? else {
            return Ok(None);
        };
        if h.state != HandoffState::Requested {
            return Ok(None);
        }
        let Some(s) = self.store.get_session(session).await? else {
            return Ok(None);
        };
        if rules::safe_point(&self.safe_input(&s, true, now).await?).is_err() {
            return Ok(None);
        }
        let Some(h) = self.composing(&h, now).await? else {
            return Ok(None);
        };
        let survive = self.subagents_survive_clear(&s).await?;
        Ok(Some((h.id, compose_for(&h, survive))))
    }

    /// A turn report of `session`: going idle moves its handoff on when it is at a safe
    /// point (the ticker catches the ones still settling).
    pub async fn on_turn(&self, session: SessionId, state: Option<TurnState>) -> StoreResult<()> {
        if state == Some(TurnState::Busy) {
            if let Some(h) = self.store.live_handoff(session).await? {
                self.unless_outdated(h, true).await?;
            }
            return self.started_work(session).await;
        }
        if state != Some(TurnState::Idle) {
            return Ok(());
        }
        if let Some(h) = self.store.live_handoff(session).await? {
            self.advance(h, self.clock.now()).await?;
        }
        Ok(())
    }

    /// SessionStart of `r.session`: records where it runs, finds the handoff it continues
    /// (its own, or by the re-key match), consumes it and re-keys the old session's work.
    /// Returns it to inject.
    pub async fn on_session_start(
        &self,
        r: &Resolved,
        report: &StartReport<'_>,
    ) -> StoreResult<Option<Handoff>> {
        let now = self.clock.now();
        let session = r.session.id;
        self.store
            .record_runtime(&RuntimeReport {
                harness_session: report.harness_session,
                harness_pid: report.harness_pid,
                driver: report.locator.map(|l| Some(l.driver)),
                pane_id: report.locator.map(|l| Some(l.pane_id.as_str())),
                ..RuntimeReport::empty(session, now)
            })
            .await?;
        // A compaction is not a fresh session: it continues with the resume block. A hook
        // unsure of its session (a Codex thread not bound to this bridge) consumes nothing.
        if report.source == Some("compact") || !report.consume {
            return Ok(None);
        }
        let own = self.store.live_handoff(session).await?;
        // A clear (or a new start) before the save: there is nothing left to write it from.
        if let Some(h) = &own
            && matches!(report.source, Some("clear" | "startup"))
            && matches!(h.state, HandoffState::Requested | HandoffState::Composing)
        {
            self.cancel(h.id, text::CLEARED_UNSAVED).await?;
        }
        let own = own.filter(|h| CONSUMABLE.contains(&h.state));
        let found = match own {
            Some(h) => Some(h),
            None => {
                let pane = report.locator.map(|l| l.pane_id.as_str());
                // A relaunch has a new pid: only the pane can match it.
                // Threads of a shared daemon (Codex's app-server) share its pid: only the pane
                // can tell them apart.
                let (pid, pane) =
                    if report.source == Some("startup") || shares_harness_pid(&r.agent.harness) {
                        (None, pane)
                    } else {
                        (
                            report.harness_pid,
                            pane.filter(|_| report.harness_pid.is_none()),
                        )
                    };
                self.store
                    .rekey_match(&RekeyMatch {
                        to: session,
                        agent: r.agent.id,
                        host: &r.agent.host,
                        harness_pid: pid,
                        pane_id: pane,
                        since: now - rules::REKEY_WINDOW,
                    })
                    .await?
            }
        };
        let Some(h) = found else {
            return Ok(None);
        };
        // A handoff its session worked past is not injected (and not asked again: the
        // session was just cleared).
        let Some(h) = self.unless_outdated(h, false).await? else {
            return Ok(None);
        };
        // Consume first: of two SessionStarts racing, only the one that consumed re-keys.
        let Some(consumed) = self.store.consume_handoff(h.id, session, now).await? else {
            return Ok(None);
        };
        self.metrics.handoff_transition(consumed.state);
        self.store
            .rekey_session(h.session_id, session, h.id, h.trigger, now)
            .await?;
        self.emit(&consumed).await;
        Ok(Some(consumed))
    }

    /// A bridge registered `r.session` running under `harness_pid`: re-keys the work of a
    /// session that consumed a handoff from the same harness process within
    /// `REKEY_WINDOW` (the hook ran before the new bridge registered).
    pub async fn on_register(&self, r: &Resolved, harness_pid: Option<u32>) -> StoreResult<()> {
        let Some(pid) = harness_pid else {
            return Ok(());
        };
        // A shared daemon's pid names no one thread: registering under it proves nothing.
        if shares_harness_pid(&r.agent.harness) {
            return Ok(());
        }
        let now = self.clock.now();
        let session = r.session.id;
        self.store
            .record_runtime(&RuntimeReport {
                harness_pid: Some(pid),
                ..RuntimeReport::empty(session, now)
            })
            .await?;
        let consumed = self
            .store
            .list_handoffs(&HandoffQuery {
                agent: Some(r.agent.id),
                states: vec![HandoffState::Consumed],
                limit: 20,
                ..HandoffQuery::default()
            })
            .await?;
        for h in consumed {
            let (Some(to), Some(at)) = (h.to_session_id, h.consumed_at) else {
                continue;
            };
            if to == session || at < now - rules::REKEY_WINDOW {
                continue;
            }
            let same_process = self
                .store
                .session_runtime(&[to])
                .await?
                .first()
                .is_some_and(|rt| rt.harness_pid == Some(pid));
            if same_process {
                self.store
                    .rekey_session(to, session, h.id, h.trigger, now)
                    .await?;
                // The registering session is where the handoff now continues: its continue
                // prompt goes here, and a further restart moves the work from here. A continue
                // the previous session already got (or skipped) stays settled.
                let settled = self.continue_settled(to, at).await?;
                if let Some(h) = self.store.retarget_handoff(h.id, to, session, now).await? {
                    if settled {
                        self.wake
                            .skip_continue(
                                session,
                                "the continue prompt was settled in the previous session",
                            )
                            .await?;
                    }
                    self.emit(&h).await;
                }
                break;
            }
        }
        Ok(())
    }

    /// The harness is compacting `session`: a handoff not yet reset is cancelled (the
    /// compacted session continues with the resume block; the body stays readable).
    pub async fn on_pre_compact(&self, session: SessionId) -> StoreResult<()> {
        let Some(h) = self.store.live_handoff(session).await? else {
            return Ok(());
        };
        let why = match h.state {
            HandoffState::Requested | HandoffState::Composing => {
                "Compacted before the handoff was saved"
            }
            HandoffState::Saved => "Compacted before the reset",
            HandoffState::AwaitingClear => "Compacted before the clear",
            _ => return Ok(()),
        };
        self.cancel(h.id, why).await?;
        Ok(())
    }

    /// The bridge of `session` reports how the reset of `handoff` went. `Ready` (its check
    /// just before it types) cancels a handoff whose session started a turn or was woken
    /// since the reset began, and asks again; `Sent` keeps it `resetting` (the SessionStart
    /// of the clear consumes it, or `RESET_CONFIRM` falls back); `Refused` and `Failed` do
    /// the same check, then fall back to the human at once, with the bridge's detail. `false` when the handoff is not
    /// that session's, or not resetting (or no longer wanted).
    pub async fn reset_result(
        &self,
        session: SessionId,
        handoff: HandoffId,
        report: ResetReport,
        detail: Option<&str>,
    ) -> StoreResult<bool> {
        let Some(h) = self.store.get_handoff(handoff).await? else {
            return Ok(false);
        };
        if h.session_id != session || h.state != HandoffState::Resetting {
            return Ok(false);
        }
        if matches!(report, ResetReport::Sent) {
            return Ok(true);
        }
        // Not only `Ready`: a driver refuses a pane busy with a turn since the reset, and
        // that handoff is outdated (asked again), not the human's to clear.
        let wanted = self.still_wanted(h.clone()).await?;
        if !wanted || matches!(report, ResetReport::Ready) {
            return Ok(wanted);
        }
        let why = detail
            .map(|d| d.chars().take(300).collect::<String>())
            .unwrap_or_else(|| "the pane driver could not clear the session".to_string());
        let change = HandoffChange {
            reset_mode: Some(ResetMode::Human),
            detail: Some(&why),
            ..HandoffChange::to(HandoffState::AwaitingClear, self.clock.now())
        };
        let moved = self
            .transition(h.id, &[HandoffState::Resetting], &change)
            .await?;
        if let Some(m) = &moved {
            self.emit(m).await;
        }
        Ok(moved.is_some())
    }

    /// Whether `session` is being handed off (it holds a live handoff): autonomy's hold
    /// (session handoff design, "With autonomy") reads this so it neither nudges nor routes
    /// work to a session that is about to be cleared.
    ///
    /// TODO(axl-19bc3bff): autonomy's resume (#103) and chain PRs have not merged. When they
    /// do: add `Hold::HandoffInProgress` ("handing off") from this check in autonomy's
    /// candidate read, make a session whose `task_done` handoff was consumed within
    /// `CHAIN_WINDOW` a chain target (its `to_session_id`), and send no continue prompt
    /// when the project's autonomy mode chains (the routed wake is the first prompt).
    pub async fn in_progress(&self, session: SessionId) -> StoreResult<bool> {
        Ok(self.store.live_handoff(session).await?.is_some())
    }

    /// One bus event (the subscriber): a task its session just finished (moved to `done`
    /// or `delivering` by a `Done` event, whoever moved it) may ask for a handoff (trigger
    /// `task_done`). Other events about a finished task (the human's ack, a later delivery
    /// stage) are not a finish.
    pub async fn on_event(&self, event: &Event) -> StoreResult<()> {
        let Event::TaskChanged {
            id, status, kind, ..
        } = *event
        else {
            return Ok(());
        };
        if kind != TaskEventKind::Done
            || !matches!(status, TaskStatus::Done | TaskStatus::Delivering)
        {
            return Ok(());
        }
        let Some(task) = self.store.get_task(id).await? else {
            return Ok(());
        };
        let Some(session) = task.owner_session_id else {
            return Ok(());
        };
        let Some(s) = self.store.get_session(session).await? else {
            return Ok(());
        };
        let settings = settings::effective(&*self.store, Some(task.project_id))
            .await?
            .handoff();
        let mode = self.reset_mode(session).await?;
        let holds_other = self.holds_any(&s).await?;
        if !self.task_done_due(task.project_id, &settings, mode, holds_other) {
            return Ok(());
        }
        // A refusal (not live, one already under way) leaves it be.
        let _ = self
            .request(
                session,
                HandoffTrigger::TaskDone,
                HandoffBy::Axle,
                Some(task.id),
            )
            .await?;
        Ok(())
    }

    /// Feeds every bus event to [`Self::on_event`] until `shutdown` fires; a lagged
    /// subscriber skips what it missed (a missed finished task just asks for no handoff).
    pub fn spawn_subscriber(
        self: Arc<Self>,
        bus: &EventBus,
        shutdown: Shutdown,
    ) -> tokio::task::JoinHandle<()> {
        let mut rx = bus.subscribe_local();
        tokio::spawn(async move {
            loop {
                let next = tokio::select! {
                    next = rx.recv() => next,
                    () = shutdown.wait() => break,
                };
                match next {
                    Ok(e) => {
                        if let Err(err) = self.on_event(&e).await {
                            eprintln!("axl: handoff after a task change failed: {err}");
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        })
    }

    /// The context trigger (spec "Context filling"): with `handoff.enabled` and
    /// `handoff.on_context`, a fresh reading at or over `handoff.context_percent` asks for a
    /// handoff, once per episode. An episode ends when the context shrinks (a compaction or
    /// a clear) after the session's last context handoff, which is no longer live: a reading
    /// below the threshold since it was asked (kept as `context_low_at`), or this reading
    /// lower than the one it was asked at.
    async fn context_trigger(
        &self,
        session: SessionId,
        reading: &ContextReading,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        let Some(s) = self.store.get_session(session).await? else {
            return Ok(());
        };
        let Some(project) = self
            .store
            .get_agent(s.agent_id)
            .await?
            .and_then(|a| a.project_id)
        else {
            return Ok(());
        };
        let settings = settings::effective(&*self.store, Some(project))
            .await?
            .handoff();
        let input = |episode_done| rules::ContextInput {
            enabled: settings.enabled,
            on_context: settings.on_context,
            threshold: settings.context_percent,
            reading: Some((reading.percent, reading.at)),
            now,
            episode_done,
        };
        let ask = |i: &rules::ContextInput| {
            self.lifecycle.handoff(
                Some(project),
                &crate::service::lifecycle::HandoffInput::Context(i),
            )
        };
        // Below the policy's trigger (asked with the trigger's switches on and the reading
        // fresh, so only the level counts): remembered even while a handoff is live, it ends
        // the episode for the next one. The built-in policy's trigger is the setting.
        let low = !ask(&rules::ContextInput {
            enabled: true,
            on_context: true,
            now: reading.at,
            ..input(false)
        });
        if low {
            self.store
                .record_runtime(&RuntimeReport {
                    context_low_at: Some(reading.at),
                    ..RuntimeReport::empty(session, now)
                })
                .await?;
        }
        // The policy decides with the reading in hand, below the setting's threshold too (a
        // policy may hand off earlier). Asked first as if no episode were done, so a reading
        // it would not act on costs no further reads; the built-in policy answers `false`
        // for every reading below the threshold, as before.
        if !ask(&input(false)) {
            return Ok(());
        }
        if self.store.live_handoff(session).await?.is_some() {
            return Ok(());
        }
        let last = self
            .store
            .list_handoffs(&HandoffQuery {
                session: Some(session),
                limit: 20,
                ..HandoffQuery::default()
            })
            .await?
            .into_iter()
            .find(|h| {
                h.trigger == HandoffTrigger::Context || h.origin == Some(HandoffOrigin::Context)
            });
        let low_at = self
            .store
            .session_runtime(&[session])
            .await?
            .into_iter()
            .next()
            .and_then(|r| r.context_low_at);
        let episode_done = last.is_some_and(|h| {
            h.state.is_live()
                || (low_at.is_none_or(|low| low < h.created_at)
                    && h.context_percent.is_none_or(|p| reading.percent >= p))
        });
        let due = ask(&input(episode_done));
        if due {
            let _ = self
                .request(session, HandoffTrigger::Context, HandoffBy::Axle, None)
                .await?;
        }
        Ok(())
    }

    /// Expiry, dead sessions, the reset fallback, safe-point moves and continue prompts.
    pub async fn tick(&self) -> StoreResult<()> {
        self.metrics
            .timed_tick(crate::metrics::TickLoop::Handoff, self.tick_pass())
            .await
    }

    /// The body of [`Self::tick`].
    async fn tick_pass(&self) -> StoreResult<()> {
        let now = self.clock.now();
        if self.idle_check
            && !self
                .store
                .handoff_tick_due(now - rules::CONTINUE_WINDOW)
                .await?
        {
            // No live handoff and none consumed in the continue window: nothing to do.
            return Ok(());
        }
        for h in self
            .store
            .due_handoffs(now - rules::COMPOSE_TIMEOUT, now - rules::RESET_CONFIRM)
            .await?
        {
            let change = match h.state {
                HandoffState::Composing if h.compose_count < rules::COMPOSE_MAX => {
                    HandoffChange::to(HandoffState::Requested, now)
                }
                HandoffState::Composing => HandoffChange {
                    detail: Some("Not saved"),
                    ..HandoffChange::to(HandoffState::Expired, now)
                },
                HandoffState::Resetting => HandoffChange {
                    reset_mode: Some(ResetMode::Human),
                    detail: Some("No new session after the clear"),
                    ..HandoffChange::to(HandoffState::AwaitingClear, now)
                },
                _ => continue,
            };
            if let Some(h) = self.transition(h.id, &[h.state], &change).await? {
                self.emit(&h).await;
            }
        }
        let live = self
            .store
            .list_handoffs(&HandoffQuery {
                states: HandoffState::LIVE.to_vec(),
                limit: 500,
                ..HandoffQuery::default()
            })
            .await?;
        for h in live {
            let alive = self
                .store
                .get_session(h.session_id)
                .await?
                .is_some_and(|s| s.last_heartbeat_at >= now - self.presence_stale);
            if alive {
                let Some(h) = self.unless_outdated(h, true).await? else {
                    continue;
                };
                self.advance(h, now).await?;
            } else {
                self.cancel(h.id, "Session ended").await?;
            }
        }
        let consumed = self
            .store
            .list_handoffs(&HandoffQuery {
                states: vec![HandoffState::Consumed],
                limit: 100,
                ..HandoffQuery::default()
            })
            .await?;
        for h in consumed {
            if h.consumed_at
                .is_some_and(|at| at >= now - rules::CONTINUE_WINDOW)
            {
                self.send_continue(&h, now).await?;
            }
        }
        Ok(())
    }

    /// Runs `tick` every `rules::HANDOFF_TICK` until `shutdown` fires; a failed tick is logged.
    pub fn spawn_ticker(self: Arc<Self>, shutdown: Shutdown) -> tokio::task::JoinHandle<()> {
        tokio::spawn(self.run_ticker(shutdown))
    }

    pub(crate) async fn run_ticker(self: Arc<Self>, shutdown: Shutdown) {
        let mut every = tokio::time::interval(rules::HANDOFF_TICK);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = every.tick() => {
                    if let Err(e) = self.tick().await {
                        eprintln!("axl: handoff tick failed: {e}");
                    }
                }
                () = shutdown.wait() => break,
            }
        }
    }

    /// `h` when it still stands. A saved (or awaiting the clear) handoff whose session kept
    /// working since the save (`rules::outdated`) is cancelled as outdated instead, and with
    /// `reask` asked again once; a resetting one is never judged (its clear is under way).
    /// `None` when it was cancelled, or moved on before it could be.
    async fn unless_outdated(&self, h: Handoff, reask: bool) -> StoreResult<Option<Handoff>> {
        let stale = [HandoffState::Saved, HandoffState::AwaitingClear];
        let Some(saved_at) = h.saved_at.filter(|_| stale.contains(&h.state)) else {
            return Ok(Some(h));
        };
        let Some(s) = self.store.get_session(h.session_id).await? else {
            return Ok(Some(h));
        };
        let wakes = self.wakes_since(h.session_id, saved_at).await?;
        if !rules::outdated(saved_at, s.turn_state, s.turn_state_at, wakes) {
            return Ok(Some(h));
        }
        self.cancel_outdated(&h, &stale, &s, reask).await?;
        Ok(None)
    }

    /// Whether the resetting `h` may still be typed: not when its session started a turn,
    /// was woken, or had a subagent finish since the reset began or the save
    /// (`rules::turned_since_reset`); it is then cancelled as outdated and asked again.
    async fn still_wanted(&self, h: Handoff) -> StoreResult<bool> {
        let (Some(reset_at), Some(saved_at)) = (h.reset_at, h.saved_at) else {
            return Ok(true);
        };
        let Some(s) = self.store.get_session(h.session_id).await? else {
            return Ok(true);
        };
        let wakes = self.wakes_since(h.session_id, saved_at).await?;
        let finished = self
            .store
            .list_delegations(
                &DelegationQuery {
                    session: Some(s.id),
                    ..DelegationQuery::default()
                },
                self.clock.now(),
            )
            .await?
            .iter()
            .any(|d| d.finished_at.is_some_and(|at| at > saved_at));
        if !rules::turned_since_reset(reset_at, s.turn_state_at, wakes, finished) {
            return Ok(true);
        }
        self.cancel_outdated(&h, &[HandoffState::Resetting], &s, true)
            .await?;
        Ok(false)
    }

    /// Cancels `h` (still in one of `from`) as outdated, and with `reask` asks again.
    async fn cancel_outdated(
        &self,
        h: &Handoff,
        from: &[HandoffState],
        s: &Session,
        reask: bool,
    ) -> StoreResult<()> {
        let change = HandoffChange {
            detail: Some(text::OUTDATED),
            ..HandoffChange::to(HandoffState::Cancelled, self.clock.now())
        };
        // Guarded: of this and a consume racing, one wins.
        let Some(cancelled) = self.transition(h.id, from, &change).await? else {
            return Ok(());
        };
        self.emit(&cancelled).await;
        if reask {
            self.reask(&cancelled, s).await?;
        }
        Ok(())
    }

    /// Wakes sent to `session` since `since`, other than a handoff's compose and continue.
    async fn wakes_since(&self, session: SessionId, since: OffsetDateTime) -> StoreResult<u32> {
        let mut q = AttemptQuery {
            kind: WakeKind::Wake,
            outcome: WakeOutcome::Sent,
            session: Some(session),
            task: None,
            from_agent: None,
            triggers: None,
            since,
            per_prompt: false,
        };
        let all = self.store.count_wake_attempts(&q).await?;
        q.triggers = Some(vec![
            WakeTrigger::HandoffCompose,
            WakeTrigger::HandoffContinue,
        ]);
        let own = self.store.count_wake_attempts(&q).await?;
        Ok(all.saturating_sub(own))
    }

    /// Asks again for the handoff `cancelled` replaced, once (not when the one before it
    /// was outdated too), and only while its trigger still holds: a human request always,
    /// the context while the lifecycle policy still asks at the latest reading (by default
    /// at or over `handoff.context_percent`), a finished task
    /// while the task-done rule still asks.
    async fn reask(&self, cancelled: &Handoff, s: &Session) -> StoreResult<()> {
        let mut history = self
            .store
            .list_handoffs(&HandoffQuery {
                session: Some(cancelled.session_id),
                limit: 20,
                ..HandoffQuery::default()
            })
            .await?
            .into_iter()
            .skip_while(|h| h.id != cancelled.id);
        let previous = history.nth(1);
        if previous.is_some_and(|p| {
            p.state == HandoffState::Cancelled && p.detail.as_deref() == Some(text::OUTDATED)
        }) {
            return Ok(());
        }
        let settings = settings::effective(&*self.store, Some(cancelled.project_id))
            .await?
            .handoff();
        let due = match cancelled.trigger {
            // The agent decided its context was full: it starts another itself if still so.
            HandoffTrigger::Human => cancelled.origin != Some(HandoffOrigin::Context),
            HandoffTrigger::Context => {
                // The same policy decision as the context trigger, so a policy's own
                // threshold holds here too. Asked as of the reading (`now` its time), so its
                // age does not count, and outside any episode: this replaces the cancelled one.
                match self.runtime(s.id).await?.and_then(|r| r.context) {
                    Some(r) => self.lifecycle.handoff(
                        Some(cancelled.project_id),
                        &crate::service::lifecycle::HandoffInput::Context(&rules::ContextInput {
                            enabled: settings.enabled,
                            on_context: settings.on_context,
                            threshold: settings.context_percent,
                            reading: Some((r.percent, r.at)),
                            now: r.at,
                            episode_done: false,
                        }),
                    ),
                    None => false,
                }
            }
            HandoffTrigger::TaskDone => {
                let mode = self.reset_mode(s.id).await?;
                let holds_other = self.holds_any(s).await?;
                self.task_done_due(cancelled.project_id, &settings, mode, holds_other)
            }
        };
        if due {
            // A refusal (not live, one already under way) leaves it be.
            let _ = self
                .ask(
                    s.id,
                    cancelled.trigger,
                    cancelled.requested_by,
                    cancelled.task_id,
                    Some(text::REASKED),
                    None,
                    // A reading from before the cancelled handoff was reset (or saved) may
                    // be the cleared context's (Codex keeps its Axle session through
                    // `/clear`): only a newer one is shown.
                    Some(
                        cancelled
                            .reset_at
                            .or(cancelled.saved_at)
                            .unwrap_or(cancelled.created_at),
                    ),
                )
                .await?;
        }
        Ok(())
    }

    /// Moves a live handoff on at a safe point: a requested one gets the compose wake, a
    /// saved one is reset.
    async fn advance(&self, h: Handoff, now: OffsetDateTime) -> StoreResult<()> {
        let Some(s) = self.store.get_session(h.session_id).await? else {
            return Ok(());
        };
        match h.state {
            HandoffState::Requested => {
                self.try_compose_wake(h, &s, now).await?;
            }
            // `save` stamps the turn busy, so an idle session has ended the saving turn: no
            // settle (the driver checks idle itself, and `Ready` catches a turn since).
            HandoffState::Saved
                if rules::safe_point(
                    &self
                        .safe_input(&s, s.turn_state == TurnState::Idle, now)
                        .await?,
                )
                .is_ok() =>
            {
                // Not before the idle just read: a ticker's `now` can predate it, and
                // `still_wanted` would take that idle for a turn since the reset.
                let at = s.turn_state_at.map_or(now, |at| at.max(now));
                self.start_reset(&h, at).await?;
            }
            _ => {}
        }
        Ok(())
    }

    /// The reset of a saved handoff at a safe point. Until the pane drivers land every reset
    /// is the human's: `awaiting_clear`, shown in Needs you.
    async fn start_reset(&self, h: &Handoff, now: OffsetDateTime) -> StoreResult<()> {
        let runtime = self.runtime(h.session_id).await?;
        let mode = rules::mode(self.allowed_driver(h.project_id).await?, runtime.as_ref());
        let change = match mode {
            Mode::Driver(d) => HandoffChange {
                reset_mode: Some(ResetMode::Driver),
                driver: Some(d),
                ..HandoffChange::to(HandoffState::Resetting, now)
            },
            Mode::Human => HandoffChange {
                reset_mode: Some(ResetMode::Human),
                ..HandoffChange::to(HandoffState::AwaitingClear, now)
            },
        };
        let Some(moved) = self
            .transition(h.id, &[HandoffState::Saved], &change)
            .await?
        else {
            return Ok(());
        };
        self.emit(&moved).await;
        if let (Mode::Driver(driver), Some(bus)) = (mode, &self.events) {
            bus.emit(Event::ResetRequested {
                session: moved.session_id,
                handoff: moved.id,
                driver,
                expect: runtime.and_then(|r| r.harness_session),
                id: format!("reset-{}", uuid::Uuid::now_v7()),
            })
            .await;
        }
        Ok(())
    }

    /// The session's runtime row, if it has one.
    async fn runtime(&self, session: SessionId) -> StoreResult<Option<SessionRuntime>> {
        Ok(self
            .store
            .session_runtime(&[session])
            .await?
            .into_iter()
            .next())
    }

    /// `handoff.driver` for `project` (`None`: always the human).
    async fn allowed_driver(&self, project: ProjectId) -> StoreResult<Option<PaneDriver>> {
        Ok(settings::effective(&*self.store, Some(project))
            .await?
            .handoff()
            .driver)
    }

    /// How `session` will be reset (`rules::mode`): its pane driver when one is on record,
    /// usable and allowed by `handoff.driver`, else the human.
    async fn reset_mode(&self, session: SessionId) -> StoreResult<Mode> {
        let Some(s) = self.store.get_session(session).await? else {
            return Ok(Mode::Human);
        };
        let project = self
            .store
            .get_agent(s.agent_id)
            .await?
            .and_then(|a| a.project_id);
        let allowed = match project {
            Some(p) => self.allowed_driver(p).await?,
            None => None,
        };
        Ok(rules::mode(allowed, self.runtime(session).await?.as_ref()))
    }

    /// Wakes an idle `requested` handoff's session with the compose text, when it has a wake
    /// channel and is at a safe point; then it is `composing`. Returns the handoff as it is.
    async fn try_compose_wake(
        &self,
        h: Handoff,
        s: &Session,
        now: OffsetDateTime,
    ) -> StoreResult<Handoff> {
        if h.state != HandoffState::Requested
            || s.wake_channel == WakeChannel::None
            || rules::safe_point(&self.safe_input(s, false, now).await?).is_err()
        {
            return Ok(h);
        }
        let survive = self.subagents_survive_clear(s).await?;
        let sent = self
            .wake
            .wake_handoff(s.id, WakeTrigger::HandoffCompose, compose_for(&h, survive))
            .await?;
        if sent.is_none() {
            return Ok(h);
        }
        Ok(self.composing(&h, now).await?.unwrap_or(h))
    }

    /// `requested → composing`, counting one more compose request.
    async fn composing(&self, h: &Handoff, now: OffsetDateTime) -> StoreResult<Option<Handoff>> {
        let out = self
            .transition(
                h.id,
                &[HandoffState::Requested],
                &HandoffChange {
                    bump_compose: true,
                    ..HandoffChange::to(HandoffState::Composing, now)
                },
            )
            .await?;
        if let Some(h) = &out {
            self.emit(h).await;
        }
        Ok(out)
    }

    /// The continue prompt of a consumed handoff, once: not when the fresh session went busy
    /// after it received the handoff (the human typed first), and not for a finished task
    /// when the session holds nothing.
    async fn send_continue(&self, h: &Handoff, now: OffsetDateTime) -> StoreResult<()> {
        let (Some(to), Some(at)) = (h.to_session_id, h.consumed_at) else {
            return Ok(());
        };
        let Some(s) = self.store.get_session(to).await? else {
            return Ok(());
        };
        if h.trigger == HandoffTrigger::TaskDone && !self.holds_any(&s).await? {
            return Ok(());
        }
        if self.continue_settled(to, at).await? || now - at > rules::CONTINUE_WINDOW {
            return Ok(());
        }
        self.wake
            .wake_handoff(to, WakeTrigger::HandoffContinue, text::CONTINUE.to_string())
            .await?;
        Ok(())
    }

    /// Whether `h` was loaded into a session that no continue prompt reached and that has
    /// not started work (Needs you: "Handoff loaded — say anything to continue"): no continue
    /// was sent or skipped, the session made no tool call and went busy since, and either
    /// it has no wake channel or the continue window passed. For `LOADED_SHOWN`.
    pub async fn loaded_waiting(&self, h: &Handoff) -> StoreResult<bool> {
        let (Some(to), Some(at)) = (h.to_session_id, h.consumed_at) else {
            return Ok(false);
        };
        let now = self.clock.now();
        if h.state != HandoffState::Consumed || now - at > rules::LOADED_SHOWN {
            return Ok(false);
        }
        let Some(s) = self.store.get_session(to).await? else {
            return Ok(false);
        };
        let started = s.last_tool_call_at > at
            || (s.turn_state == TurnState::Busy && s.turn_state_at.is_some_and(|t| t >= at));
        if started {
            return Ok(false);
        }
        // A task-done handoff with nothing held gets no continue: the fresh session is done.
        if h.trigger == HandoffTrigger::TaskDone && !self.holds_any(&s).await? {
            return Ok(false);
        }
        if s.wake_channel != WakeChannel::None && now - at <= rules::CONTINUE_WINDOW {
            return Ok(false);
        }
        Ok(!self.continue_settled(to, at).await?)
    }

    /// `loaded_waiting` for each of `hs`, in a constant number of reads (Needs you lists up
    /// to 100 handoffs): their sessions in one read, the held tasks once per held status
    /// (only when a task-done handoff needs them), and the continue prompts sent or skipped
    /// to all of them in one read per outcome.
    pub async fn loaded_waiting_many(&self, hs: &[Handoff]) -> StoreResult<Vec<bool>> {
        let now = self.clock.now();
        let candidate = |h: &Handoff| match (h.to_session_id, h.consumed_at) {
            (Some(to), Some(at))
                if h.state == HandoffState::Consumed && now - at <= rules::LOADED_SHOWN =>
            {
                Some((to, at))
            }
            _ => None,
        };
        let wanted: Vec<SessionId> = hs.iter().filter_map(candidate).map(|(to, _)| to).collect();
        if wanted.is_empty() {
            return Ok(vec![false; hs.len()]);
        }
        let sessions: HashMap<SessionId, Session> = self
            .store
            .get_sessions(&wanted)
            .await?
            .into_iter()
            .map(|s| (s.id, s))
            .collect();
        let mut held: Option<HashSet<SessionId>> = None;
        let mut out = vec![false; hs.len()];
        let mut settle: Vec<(usize, SessionId, OffsetDateTime)> = Vec::new();
        for (i, h) in hs.iter().enumerate() {
            let Some((to, at)) = candidate(h) else {
                continue;
            };
            let Some(s) = sessions.get(&to) else {
                continue;
            };
            let started = s.last_tool_call_at > at
                || (s.turn_state == TurnState::Busy && s.turn_state_at.is_some_and(|t| t >= at));
            if started {
                continue;
            }
            if h.trigger == HandoffTrigger::TaskDone {
                if held.is_none() {
                    let mut set = HashSet::new();
                    for status in HELD {
                        for t in self
                            .store
                            .list_tasks(&TaskFilter {
                                status: Some(status),
                                ..TaskFilter::default()
                            })
                            .await?
                        {
                            set.extend(t.owner_session_id);
                        }
                    }
                    held = Some(set);
                }
                if !held.as_ref().is_some_and(|set| set.contains(&s.id)) {
                    continue;
                }
            }
            if s.wake_channel != WakeChannel::None && now - at <= rules::CONTINUE_WINDOW {
                continue;
            }
            settle.push((i, to, at));
        }
        if settle.is_empty() {
            return Ok(out);
        }
        let ids: Vec<SessionId> = settle.iter().map(|(_, to, _)| *to).collect();
        let since = settle
            .iter()
            .map(|(_, _, at)| *at)
            .min()
            .expect("not empty");
        let mut last: HashMap<SessionId, OffsetDateTime> = HashMap::new();
        for outcome in [WakeOutcome::Sent, WakeOutcome::Skipped] {
            let q = AttemptQuery {
                kind: WakeKind::Wake,
                outcome,
                session: None,
                task: None,
                from_agent: None,
                triggers: Some(vec![WakeTrigger::HandoffContinue]),
                since,
                per_prompt: false,
            };
            for (s, at) in self.store.last_wake_attempts(&q, &ids).await? {
                let e = last.entry(s).or_insert(at);
                *e = (*e).max(at);
            }
        }
        for (i, to, at) in settle {
            out[i] = last.get(&to).is_none_or(|l| *l < at);
        }
        Ok(out)
    }

    /// Whether the continue prompt for `session` since `at` was sent, or skipped because
    /// the session started work first.
    async fn continue_settled(&self, session: SessionId, at: OffsetDateTime) -> StoreResult<bool> {
        for outcome in [WakeOutcome::Sent, WakeOutcome::Skipped] {
            let n = self
                .store
                .count_wake_attempts(&AttemptQuery {
                    kind: WakeKind::Wake,
                    outcome,
                    session: Some(session),
                    task: None,
                    from_agent: None,
                    triggers: Some(vec![WakeTrigger::HandoffContinue]),
                    since: at,
                    per_prompt: false,
                })
                .await?;
            if n > 0 {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// `session` went busy: a handoff it received and was not yet sent the continue prompt
    /// for gets none (the human, or another wake, started the work first).
    async fn started_work(&self, session: SessionId) -> StoreResult<()> {
        let Some(s) = self.store.get_session(session).await? else {
            return Ok(());
        };
        // Only a busy state the store accepted counts (a stale report was dropped by
        // `report_turn_at`), and only one it entered after the handoff was consumed.
        let Some(busy_at) = s.turn_state_at.filter(|_| s.turn_state == TurnState::Busy) else {
            return Ok(());
        };
        let now = self.clock.now();
        let consumed = self
            .store
            .list_handoffs(&HandoffQuery {
                agent: Some(s.agent_id),
                states: vec![HandoffState::Consumed],
                limit: 5,
                ..HandoffQuery::default()
            })
            .await?;
        for h in consumed {
            let Some(at) = h.consumed_at else { continue };
            if h.to_session_id == Some(session)
                && busy_at >= at
                && now - at <= rules::CONTINUE_WINDOW
                && !self.continue_settled(session, at).await?
            {
                self.wake
                    .skip_continue(
                        session,
                        "the session started work before the continue prompt",
                    )
                    .await?;
            }
        }
        Ok(())
    }

    /// Whether session `s` holds a task.
    async fn holds_any(&self, s: &Session) -> StoreResult<bool> {
        Ok(self
            .store
            .list_tasks(&TaskFilter {
                owner: Some(s.agent_id),
                ..TaskFilter::default()
            })
            .await?
            .iter()
            .any(|t| t.owner_session_id == Some(s.id) && HELD.contains(&t.status)))
    }

    /// The safe-point inputs of session `s` at `now`.
    async fn safe_input(
        &self,
        s: &Session,
        at_stop: bool,
        now: OffsetDateTime,
    ) -> StoreResult<SafeInput> {
        let open = self
            .store
            .list_delegations(
                &DelegationQuery {
                    session: Some(s.id),
                    ..DelegationQuery::default()
                },
                now,
            )
            .await?
            .iter()
            .filter(|d| matches!(d.status, DelegationStatus::Active | DelegationStatus::Quiet))
            .count();
        let subagents_survive_clear = self.subagents_survive_clear(s).await?;
        Ok(SafeInput {
            turn: s.turn_state,
            idle_for: match s.turn_state {
                TurnState::Idle => s.turn_state_at.map(|t| now - t),
                _ => None,
            },
            at_stop,
            open_delegations: u32::try_from(open).unwrap_or(u32::MAX),
            reserved: s.wake_until.is_some_and(|u| u > now),
            subagents_survive_clear,
        })
    }

    /// Whether session `s`'s subagents keep running through a reset (its agent's harness).
    async fn subagents_survive_clear(&self, s: &Session) -> StoreResult<bool> {
        Ok(self
            .store
            .get_agent(s.agent_id)
            .await?
            .is_some_and(|a| text::harness_subagents_survive_clear(&a.harness)))
    }

    /// `Store::transition_handoff`, counting a move that happened.
    async fn transition(
        &self,
        id: HandoffId,
        from: &[HandoffState],
        c: &HandoffChange<'_>,
    ) -> StoreResult<Option<Handoff>> {
        let moved = self.store.transition_handoff(id, from, c).await?;
        if let Some(h) = &moved {
            self.metrics.handoff_transition(h.state);
        }
        Ok(moved)
    }

    async fn emit(&self, h: &Handoff) {
        if let Some(bus) = &self.events {
            bus.emit(Event::HandoffChanged {
                session: h.session_id,
                handoff: h.id,
                project_id: h.project_id,
                state: h.state,
            })
            .await;
        }
    }
}

/// Whether sessions of `harness` share one harness pid (Codex threads under its app-server
/// daemon), so a pid cannot identify the session that continues a handoff.
fn shares_harness_pid(harness: &str) -> bool {
    harness == "codex"
}

/// The compose text for `h`: its trigger, context reading and finished task, and whether
/// the session's subagents survive the reset.
fn compose_for(h: &Handoff, subagents_survive_clear: bool) -> String {
    text::compose_text(
        h.trigger,
        h.context_percent,
        h.task_id.map(short_id).as_deref(),
        subagents_survive_clear,
    )
}
