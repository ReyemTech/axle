//! The bridge's wake listener (wake-up spec, bridge side). It subscribes to the server's
//! `/v1/events` stream for this session; on a wake event it hands the wake to the
//! harness's `WakeAdapter` and reports how that went to `POST /v1/wake/result`.
//!
//! It fails open like the rest of the bridge: a server outage, a bad stream or a panicking
//! round only logs once and retries after the heartbeat interval; stdio proxying is never
//! touched. Adapters fail closed: a channel whose version gate or probe fails is `none`, and
//! mail waits for the session's next turn.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::FutureExt;
use serde::Deserialize;
use serde_json::json;

use super::project::Env;
use super::reexec::{BusyGuard, DeferredKind, Reconcile};
use super::sse::SseParser;
use super::{Bridge, Config, HTTP_TIMEOUT, Rejected};
use crate::domain::{SessionId, TaskId, TurnState, WakeChannel, WakeTrigger};

/// The longest one poke may take before it counts as failed.
const POKE_TIMEOUT: Duration = Duration::from_secs(30);
/// The longest a stream may stay silent. The server's keep-alive comes every 15 s, so a
/// longer silence means a dead connection.
const STREAM_IDLE: Duration = Duration::from_secs(90);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How often `poll_loop` looks for a resume from sleep (and, when shorter, the safety poll).
const RESUME_CHECK: Duration = Duration::from_secs(5);
/// How far the wall clock may run ahead of the monotonic clock over one check before the
/// machine counts as having slept.
const RESUME_GAP: Duration = Duration::from_secs(10);
/// Longest outcome detail sent back, in characters.
const DETAIL_MAX: usize = 300;
const CANCELLED_WAKE_CAPACITY: usize = 1024;

/// How a poke turned out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PokeOutcome {
    /// The text reached the harness.
    Sent,
    /// The harness could not take it now (a prompt is open, say). The reason follows.
    Held(String),
    /// The harness declined it.
    Refused(String),
    /// Nothing reached the harness.
    Failed(String),
}

/// Validity of one wake while an adapter waits before submitting it to a harness.
#[async_trait]
pub trait WakeValidity: Send + Sync {
    /// Whether the wake may still be delivered, including a live server reservation for
    /// autonomy wakes.
    async fn is_valid(&self) -> bool;
    /// Resolves when the bridge receives a cancellation for this wake id.
    async fn cancelled(&self);
    /// Whether the wake is an autonomy wake (some adapters must avoid external queues).
    fn autonomy(&self) -> bool;
}

/// One wake to deliver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    pub text: String,
    pub task: Option<TaskId>,
    /// The server allows this wake to add input to a running turn (`steer_ok` on
    /// `WakeRequested`): human mail, or review or CI on a task the session owns.
    pub steer_ok: bool,
    /// Passed to the harness as its client message id where it has one (Codex
    /// `clientUserMessageId`), so its items can be matched to this wake.
    pub id: String,
    /// The model to run the turn on, for a wake about a task in `planning` (Codex
    /// `turn/start`'s `model`); `None` keeps the session's own.
    pub model: Option<String>,
}

impl Delivery {
    /// A delivery of `text` with a fresh id.
    pub fn new(text: impl Into<String>, task: Option<TaskId>, steer_ok: bool) -> Self {
        Self::with_id(
            format!("axl-{}", uuid::Uuid::now_v7()),
            text,
            task,
            steer_ok,
        )
    }

    /// A delivery whose id is correlated with the server wake that requested it.
    pub fn with_id(
        id: impl Into<String>,
        text: impl Into<String>,
        task: Option<TaskId>,
        steer_ok: bool,
    ) -> Self {
        Self {
            text: text.into(),
            task,
            steer_ok,
            id: id.into(),
            model: None,
        }
    }
}

/// A harness version, `major.minor.patch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version(pub u64, pub u64, pub u64);

impl Version {
    /// The first `N.N.N` (or `N.N`) in `text`, e.g. in `codex-cli 0.172.0`.
    pub fn find(text: &str) -> Option<Version> {
        text.split(|c: char| !(c.is_ascii_digit() || c == '.'))
            .find_map(|w| {
                let mut parts = w.split('.');
                let major = parts.next()?.parse().ok()?;
                let minor = parts.next()?.parse().ok()?;
                let patch = match parts.next() {
                    Some(p) => p.parse().ok()?,
                    None => 0,
                };
                Some(Version(major, minor, patch))
            })
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// A harness's version gate (harness adapters design, "Version gating"). Anything but
/// `Supported` means `wake: none`: Axle never guesses at a protocol it has not verified.
/// A version above the newest verified one is still supported (a minimum gate only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    Supported {
        version: Version,
    },
    Unsupported {
        found: Option<Version>,
        minimum: Version,
    },
    ProbeFailed(String),
}

impl Gate {
    /// The gate for `found` against `minimum`.
    pub fn check(found: Option<Version>, minimum: Version) -> Gate {
        match found {
            Some(version) if version >= minimum => Gate::Supported { version },
            found => Gate::Unsupported { found, minimum },
        }
    }

    pub fn supported(&self) -> bool {
        matches!(self, Gate::Supported { .. })
    }

    /// Why the channel is off, for `axl status` and the log; `None` when supported.
    pub fn reason(&self) -> Option<String> {
        match self {
            Gate::Supported { .. } => None,
            Gate::Unsupported {
                found: Some(v),
                minimum,
            } => Some(format!("version {v} is below the minimum {minimum}")),
            Gate::Unsupported {
                found: None,
                minimum,
            } => Some(format!("unknown version (minimum {minimum})")),
            Gate::ProbeFailed(why) => Some(why.clone()),
        }
    }
}

/// One harness's way of getting text in front of an idle session.
#[async_trait]
pub trait WakeAdapter: Send + Sync {
    /// The channel name reported to the server.
    fn channel(&self) -> WakeChannel;
    /// Whether the channel works right now; the heartbeat carries `channel()` only when it
    /// does.
    async fn check(&self) -> bool;
    /// The harness's own view of the turn, when it has one. An adapter's exact state beats
    /// the hooks' `<pid>.turn` report.
    async fn turn_state(&self) -> Option<TurnState>;
    /// Whether `turn_state` may be reported while `channel()` is `none`. A channel the
    /// store cannot hold yet (Copilot's `copilot-ui`, axl-280c2329) still has an exact turn
    /// once attached; every other adapter reports turns only while its channel is up.
    fn turns_without_channel(&self) -> bool {
        false
    }
    /// Delivers `text` to the session.
    async fn poke(&self, text: &str) -> PokeOutcome;
    /// Delivers one wake. An adapter with a controller picks start or steer here; the
    /// default pokes the text.
    async fn deliver(&self, delivery: &Delivery) -> PokeOutcome {
        self.poke(&delivery.text).await
    }
    /// Delivers only while this wake remains valid. Adapters with a queue or a delayed
    /// start override this to check validity at their final submission boundary.
    async fn deliver_guarded(
        &self,
        delivery: &Delivery,
        validity: &dyn WakeValidity,
    ) -> Option<PokeOutcome> {
        if !validity.is_valid().await {
            return None;
        }
        tokio::select! {
            biased;
            () = validity.cancelled() => None,
            outcome = self.deliver(delivery) => Some(outcome),
        }
    }
    /// Cancels an autonomy delivery that may already be queued in the harness. Most
    /// adapters only hold wakes in the bridge and need no external cancellation.
    async fn cancel_delivery(&self, _id: &str) -> Result<(), String> {
        Ok(())
    }
    /// The longest one `deliver` may take before it counts as failed.
    fn deliver_timeout(&self) -> Duration {
        POKE_TIMEOUT
    }
    /// The timeout for a guarded delivery. An adapter can extend the wait only for the
    /// wake type that may be held locally, while retaining the ordinary delivery timeout.
    fn guarded_timeout(&self, _validity: &dyn WakeValidity) -> Duration {
        self.deliver_timeout()
    }
    /// Resolves when the channel `check` found is gone (the harness side closed), so the
    /// listener checks again at once. The default never resolves.
    async fn closed(&self) {
        std::future::pending::<()>().await
    }
    /// Why the last `check` found no channel, when the adapter knows.
    fn reason(&self) -> Option<String> {
        None
    }
    /// A harness rate-limit reading this adapter has not reported yet, for `POST
    /// /v1/limits` (autonomy's subscription gate). The bridge asks after each heartbeat.
    /// The default has none.
    async fn limits(&self) -> Option<crate::usage::limits::WireLimits> {
        None
    }
    /// The models the harness can run, for `POST /v1/models`, at most once per connection.
    /// The bridge asks after each heartbeat. The default has none.
    async fn models(&self) -> Option<Vec<crate::shared::models::ReportedModel>> {
        None
    }
    /// Stops the child processes the adapter holds, before an in-place switch (`reexec`);
    /// returns the pids not reaped in `grace`, for the new process to reap. The default
    /// holds none.
    async fn stop_children(&self, _grace: Duration) -> Vec<u32> {
        Vec::new()
    }
}

/// The adapter for a harness with no wake channel: never wakeable.
pub struct NoneAdapter;

#[async_trait]
impl WakeAdapter for NoneAdapter {
    fn channel(&self) -> WakeChannel {
        WakeChannel::None
    }

    async fn check(&self) -> bool {
        false
    }

    async fn turn_state(&self) -> Option<TurnState> {
        None
    }

    async fn poke(&self, _text: &str) -> PokeOutcome {
        PokeOutcome::Failed("no wake channel".to_string())
    }
}

/// The adapter for this bridge's harness (`adapters::select_adapter`): Claude Code's inbox
/// socket or Agent SDK rewake, Codex's app-server, otherwise `NoneAdapter`.
pub fn select_adapter(config: &Config, env: &Env, harness_pid: u32) -> Box<dyn WakeAdapter> {
    super::adapters::select_adapter(config, env, harness_pid)
}

/// What a `WakeRequested` event carries that the bridge uses.
#[derive(Debug, Deserialize)]
struct WakeData {
    session: crate::domain::SessionId,
    task: Option<TaskId>,
    #[serde(default = "default_wake_trigger")]
    trigger: WakeTrigger,
    text: String,
    /// Absent from older servers: never steer.
    #[serde(default)]
    steer_ok: bool,
    /// The server's id for this wake request; absent from older servers, whose wakes are
    /// never taken for a re-send.
    #[serde(default)]
    id: Option<String>,
    /// The model for a planning wake's turn; absent otherwise and from older servers.
    #[serde(default)]
    model: Option<String>,
    /// Set only by the bridge, on the mail wake a reconcile queues ([`reconcile_wake`]): the
    /// server routed no wake for it, so its outcome is not reported.
    #[serde(default, rename = "axl_reconcile")]
    reconcile: bool,
}

impl WakeData {
    /// A mail wake (direct, reply or peer mail, with no task): the session reads its whole
    /// inbox when woken for it.
    fn is_mail(&self) -> bool {
        self.task.is_none()
            && matches!(
                self.trigger,
                WakeTrigger::DirectMessage | WakeTrigger::HumanReply | WakeTrigger::PeerMessage
            )
    }
}

/// The mail wake a reconcile queues on the idle lane, under the reconcile's own id so it is
/// delivered once.
fn reconcile_wake(session: SessionId, id: &str, count: u32) -> String {
    json!({
        "session": session,
        "task": null,
        "trigger": WakeTrigger::DirectMessage,
        "text": crate::cli::watch::mail_notice(count as usize),
        "steer_ok": false,
        "id": id,
        "axl_reconcile": true,
    })
    .to_string()
}

/// The server's answer to a reconcile (`POST /v1/wake/pending`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PendingMail {
    /// `count` messages would wake the session now; `held` more would but are held for now
    /// (asked again after the notice, as the router will not resend their wakes).
    /// `newest` is the newest message the server considered (its `cursor`).
    Wake {
        count: u32,
        held: u32,
        newest: Option<String>,
    },
    /// Some would, but are held for now (wake-ups paused, quiet hours, peer mail while the
    /// session is busy): asked again later, as the router will not resend its wake.
    Held,
    /// Nothing would wake it.
    Nothing,
}

/// Asks the server whether mail since `r` would wake `session` and, if so, queues one mail
/// wake. With `covering` (the mail wakes the stream handed over before its first position)
/// it first waits for them: once one reached the harness the session reads its whole inbox,
/// so only mail since the server made that wake is asked about; failed or cancelled ones
/// leave the
/// whole question to the server. Held
/// mail and failed requests are asked about again every heartbeat interval, until an answer settles it, a newer reconcile for the session takes over, or a switch
/// starts (the next process reconciles itself). A missing endpoint (an older server) is
/// given up silently, as the bridge fails open.
fn spawn_reconcile(
    bridge: &Bridge,
    lanes: &Lanes,
    session: SessionId,
    r: Reconcile,
    covering: Vec<Option<String>>,
) {
    let generation = bridge.inner.busy.reconciled(session);
    bridge.inner.busy.reconcile_unsettled(session, r.from_ms);
    let (bridge, lanes) = (bridge.clone(), lanes.clone());
    tokio::spawn(async move {
        let busy = &bridge.inner.busy;
        let mut after = r.after();
        if !covering.is_empty() {
            let outcomes = loop {
                if busy.switching() || !busy.reconcile_current(session, generation) {
                    return;
                }
                // A wake from a server that gives no ids cannot be followed: taken as sent.
                let outcomes: Option<Vec<bool>> = covering
                    .iter()
                    .map(|id| {
                        id.as_deref()
                            .map_or(Some(true), |id| lanes.pending.delivered(id))
                    })
                    .collect();
                if let Some(outcomes) = outcomes {
                    break outcomes;
                }
                tokio::time::sleep(bridge.inner.config.heartbeat).await;
            };
            // Narrowed only by wakes it can follow: one from a server that gives no ids may
            // have failed or been held, and when it arrived is unknown, so the whole gap is
            // asked about. Nor past mail held from an earlier reconcile (`carried`): the
            // covering wake does not show that mail woke the session.
            if outcomes.contains(&true) && !r.carried && covering.iter().all(Option::is_some) {
                // Asked from when the server made the earliest delivered wake (its id's
                // UUIDv7 time, by the server's clock), never from this machine's clock or
                // from when its result was reported: both can be later than the delivery,
                // and mail between the two would go unannounced. The wake was made before it
                // was delivered, so this never skips mail sent after the delivery; mail in
                // between is asked about again, and is not counted once read.
                let made: Option<Vec<u64>> = covering
                    .iter()
                    .flatten()
                    .filter(|id| lanes.pending.delivered(id) == Some(true))
                    .map(|id| wake_made_ms(id))
                    .collect();
                if let Some(at) = made.and_then(|made| made.into_iter().min()) {
                    let at = super::reexec::id_at(at);
                    if at > after {
                        after = at;
                    }
                }
            }
        }
        let mut attempt = 0u32;
        // The answer the last delivered notice announced while some mail was still held:
        // the same answer again is that mail still unread, not news.
        let mut announced: Option<Announced> = None;
        loop {
            if busy.switching() || !busy.reconcile_current(session, generation) {
                return;
            }
            let answer = bridge.wake_pending(&lanes.http, session, after).await;
            // A newer reconcile took over while this one asked: it answers instead.
            if !busy.reconcile_current(session, generation) {
                return;
            }
            match answer {
                Ok(PendingMail::Wake {
                    count,
                    held,
                    newest,
                }) if announced.as_ref() == Some(&(count, held, newest.clone())) => {}
                Ok(PendingMail::Wake {
                    count,
                    held,
                    newest,
                }) => {
                    let answer = (count, held, newest.clone());
                    let keys = vec![r.id.clone(), notice_key(&r.id, &answer)];
                    let id = if let Some(waiting) =
                        lanes.pending.adopt_notice(keys.clone(), answer.clone())
                    {
                        // An earlier reconcile's notice still waits for the harness (a
                        // reconnect replaced that reconcile): it announces this mail too.
                        waiting
                    } else {
                        // The first notice goes under the reconcile's own id, once however
                        // many streams owe it; a retry after a notice that did not reach
                        // the harness goes under a new one.
                        let mut id = if attempt == 0 {
                            r.id.clone()
                        } else {
                            format!("{}-{attempt}", r.id)
                        };
                        attempt += 1;
                        // Only a notice that reached the harness counts: one that was only
                        // tried (and failed, or was replaced before its retry) is sent again.
                        if attempt == 1 && lanes.pending.notice_delivered(&r.id) {
                            // This id announced mail before (streams that ended at the same
                            // position): settled only if the answer is the one it announced
                            // (the same newest message, and as much of it waking and held);
                            // newer mail, or held mail released since, gets a notice of its
                            // own.
                            let fresh = notice_key(&r.id, &answer);
                            if lanes.pending.announced().as_ref() == Some(&answer)
                                || lanes.pending.notice_delivered(&fresh)
                            {
                                if held == 0 {
                                    busy.reconcile_settled(session, generation);
                                    return;
                                }
                                // Already announced, but held mail is still asked about.
                                announced = Some((count, held, newest.clone()));
                                tokio::time::sleep(bridge.inner.config.heartbeat).await;
                                continue;
                            }
                            id = fresh;
                        }
                        lanes.pending.set_notice(&id, keys, answer);
                        lanes.send(reconcile_wake(session, &id, count));
                        id
                    };
                    // Settled only once the notice reached the harness; held, failed or
                    // deferred, the server is asked again (the mail may be read by then).
                    let sent = loop {
                        if let Some(sent) = lanes.pending.delivered(&id) {
                            break sent;
                        }
                        if !busy.reconcile_current(session, generation) {
                            return;
                        }
                        tokio::time::sleep(bridge.inner.config.heartbeat).await;
                    };
                    // Its delivery recorded the notice as sent and announced (`mark_sent`).
                    if sent {
                        // Held mail is asked about again until it wakes or is read.
                        if held == 0 {
                            busy.reconcile_settled(session, generation);
                            return;
                        }
                        announced = Some((count, held, newest));
                    }
                }
                Ok(PendingMail::Nothing) | Err(Rejected::NotFound) => {
                    busy.reconcile_settled(session, generation);
                    return;
                }
                Ok(PendingMail::Held) | Err(Rejected::Other(_)) => {}
            }
            tokio::time::sleep(bridge.inner.config.heartbeat).await;
        }
    });
}

/// A reconcile answer a notice announced: how many messages would wake the session, how
/// many more were held, and the newest message the server considered.
type Announced = (u32, u32, Option<String>);

/// The id of reconcile `id`'s notice for `answer`: a later notice under the same reconcile
/// id for newer mail, or for held mail released since.
fn notice_key(id: &str, (count, held, newest): &Announced) -> String {
    format!(
        "{id}-{}-{count}-{held}",
        newest.as_deref().unwrap_or("unknown")
    )
}

/// When the server made wake `id` (Unix ms, the server's clock): the UUIDv7 time of a
/// `wake-<uuid>` id. `None` for an id of another shape, which then narrows nothing.
fn wake_made_ms(id: &str) -> Option<u64> {
    let uuid: uuid::Uuid = id.strip_prefix("wake-")?.parse().ok()?;
    let (secs, nanos) = uuid.get_timestamp()?.to_unix();
    secs.checked_mul(1000)?
        .checked_add(u64::from(nanos / 1_000_000))
}

/// An HTTP `Date` (IMF-fixdate, `Sun, 06 Nov 1994 08:49:37 GMT`) as Unix ms.
fn http_date_ms(date: &str) -> Option<u64> {
    let format = time::macros::format_description!(
        "[weekday repr:short], [day] [month repr:short] [year] [hour]:[minute]:[second] GMT"
    );
    let at = time::PrimitiveDateTime::parse(date, &format)
        .ok()?
        .assume_utc();
    u64::try_from(at.unix_timestamp()).ok()?.checked_mul(1000)
}

fn default_wake_trigger() -> WakeTrigger {
    WakeTrigger::HumanPost
}

/// Whether the machine was suspended over a span the wall clock measured as `wall` and the
/// monotonic clock (which stops while the machine sleeps) as `mono`. An NTP step reads as a
/// resume too, which costs one harmless reconnect.
pub fn suspended(wall: Duration, mono: Duration) -> bool {
    wall.saturating_sub(mono) > RESUME_GAP
}

/// Calls `Bridge::poll_now` after the machine resumes from sleep (a dead stream would
/// otherwise take minutes to notice, as timers do not count suspended time) and every
/// `safety_poll` (`AXL_BRIDGE_SAFETY_POLL_MS`, 5 min by default; 0 is off). Runs until the
/// process ends.
pub async fn poll_loop(bridge: Bridge) {
    let safety = bridge.inner.config.safety_poll;
    let check = if safety.is_zero() {
        RESUME_CHECK
    } else {
        safety.min(RESUME_CHECK)
    };
    let mut polled = std::time::Instant::now();
    loop {
        let (wall, mono) = (std::time::SystemTime::now(), std::time::Instant::now());
        tokio::time::sleep(check).await;
        let wall = wall.elapsed().unwrap_or_default();
        if suspended(wall, mono.elapsed()) || (!safety.is_zero() && polled.elapsed() >= safety) {
            polled = std::time::Instant::now();
            bridge.poll_now();
        }
    }
}

/// Listens for wakes until the process ends; a failing (even panicking) round never ends
/// the loop. A round that finds the adapter unusable opens no stream at all.
pub async fn wake_loop(bridge: Bridge, adapter: Arc<dyn WakeAdapter>, session: SessionId) {
    // The process session's adapter also reports its turn state on the heartbeat; a chat
    // session's adapter (OpenCode) reports its own through `/v1/turn`.
    if session == bridge.inner.config.session_id {
        bridge.set_adapter(adapter.clone());
    }
    let delay = bridge.inner.config.heartbeat;
    let headers = bridge.inner.config.client_headers();
    let clients = reqwest::Client::builder()
        .default_headers(headers.clone())
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .and_then(|stream| {
            reqwest::Client::builder()
                .default_headers(headers)
                .timeout(HTTP_TIMEOUT)
                .build()
                .map(|post| (stream, post))
        });
    let (stream_http, post_http) = match clients {
        Ok(c) => c,
        Err(e) => {
            bridge.problem(&format!("cannot build an HTTP client for wakes: {e}"));
            return;
        }
    };
    // The delivery lanes outlive every stream: a wake the adapter is holding (a Codex turn
    // that has not ended, up to 15 minutes) keeps running while the stream reconnects.
    let lanes = Lanes::new(&bridge, &adapter, session, &post_http);
    let mut poll = bridge.inner.poll.subscribe();
    loop {
        // A server from before the `X-Axl-Session` header cannot send wake-ups: this
        // session waits without a stream (and without asking again) for the rest of the
        // process; the tools and the in-place switch carry on.
        if bridge
            .inner
            .events_too_old
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            bridge.set_wake_channel(session, WakeChannel::None);
            std::future::pending::<()>().await;
        }
        let round = AssertUnwindSafe(wake_round(
            &bridge,
            &adapter,
            session,
            &stream_http,
            &lanes,
            &mut poll,
        ))
        .catch_unwind()
        .await;
        let polled = match round {
            Ok(Ok(polled)) => polled,
            Ok(Err(reason)) => {
                bridge.problem(&reason);
                false
            }
            Err(_) => {
                bridge.problem("wake listener failed unexpectedly; retrying");
                false
            }
        };
        // Stopped for an in-place switch that did not happen: listen again at once.
        if bridge.inner.busy.switching() {
            bridge.inner.busy.no_switch().await;
            continue;
        }
        // `poll_now` ended the stream: reopen it at once.
        if polled {
            continue;
        }
        tokio::select! {
            () = tokio::time::sleep(delay) => {}
            Ok(()) = poll.changed() => {}
        }
    }
}

/// The server's marker after a replay (`/v1/events?replay_from=` or `?replay_ms=`).
const REPLAY_DONE: &str = "ReplayDone";
/// The server's answer to a `replay_from` older than its outbox keeps.
const REPLAY_GONE: &str = "ReplayGone";
/// The stream's position by the server's clock (`{"at": <Unix ms>}`).
const CURSOR: &str = "Cursor";

/// The `id` of a wake or reset event's data.
fn event_id(data: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(data)
        .ok()?
        .get("id")?
        .as_str()
        .map(str::to_string)
}

/// One subscription: re-checks the adapter, then reads the stream until it ends, fails, the
/// adapter's channel closes, or `poll` changes (`Bridge::poll_now`: then `Ok(true)`).
async fn wake_round(
    bridge: &Bridge,
    adapter: &Arc<dyn WakeAdapter>,
    session: SessionId,
    stream_http: &reqwest::Client,
    lanes: &Lanes,
    poll: &mut tokio::sync::watch::Receiver<u64>,
) -> Result<bool, String> {
    // Never open a stream while an in-place switch is under way (`reexec`).
    bridge.inner.busy.no_switch().await;
    // This round is the re-read a `poll_now` asked for so far.
    poll.borrow_and_update();
    let usable = adapter.check().await;
    // This session's resets are handled on every stream it opens: the pane's locator can
    // appear after the stream did (SessionStart writes `pane.json`), and `reset` looks the
    // driver up again for each request. A pane driver needs the stream even without a wake
    // channel; with neither, the next round looks again.
    let resets = (session == bridge.inner.config.session_id)
        .then(|| Resets::new(bridge, session, lanes.http()));
    bridge.set_wake_channel(
        session,
        if usable {
            adapter.channel()
        } else {
            WakeChannel::None
        },
    );
    if !usable {
        if let Some(why) = adapter.reason() {
            bridge.problem(&format!("wake: none ({why}); mail waits for the next turn"));
        }
        if resets.is_none() || bridge.pane_driver().is_none() {
            return Ok(false);
        }
    }
    let config = &bridge.inner.config;
    let token = config.token()?;
    let busy = &bridge.inner.busy;
    // The durable reconcile this stream owes (after a switch or a reconnect), read before
    // this stream's own positions replace the last one. Only with a wake channel to use.
    let mut reconcile = usable.then(|| busy.reconcile_for(session)).flatten();
    // The mail wakes (by id) this stream handed to a lane since its last position (before
    // its first, for the reconcile it owes): once one reaches the harness, the session reads
    // its whole inbox, so a reconcile has nothing to add.
    let mut mail_wakes: Vec<Option<String>> = Vec::new();
    // After the listeners stopped for an in-place switch (`reexec`), or a stream that ended
    // moments ago: what was published since, replayed by the server; what was already
    // taken is skipped below by its id.
    let replay = busy.replay_for(session);
    // The session goes in a header, never the URL.
    let reply =
        super::receiver::open_events(stream_http, &config.server_url, &token, session, replay)
            .await
            .map_err(|e| {
                format!(
                    "wake stream: cannot reach the server at {}: {e}",
                    config.server_url
                )
            })?;
    let mut response = match reply {
        super::receiver::EventsReply::Response(r) if r.status().is_success() => r,
        super::receiver::EventsReply::Response(r) => {
            return Err(format!("wake stream rejected ({})", r.status()));
        }
        super::receiver::EventsReply::TooOld => {
            // Said once per process, however many sessions find it.
            if !bridge
                .inner
                .events_too_old
                .swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                bridge.warn(super::receiver::SERVER_TOO_OLD);
            }
            return Ok(false);
        }
        super::receiver::EventsReply::BadRequest(_) => {
            // A 400 that is not an old server's: never a replay again (a retry would only
            // repeat it), the stream itself is retried as before.
            if replay.is_some() {
                busy.replayed(session);
            }
            return Err(format!(
                "wake stream rejected ({})",
                reqwest::StatusCode::BAD_REQUEST
            ));
        }
    };
    // Wakes and resets deferred during a switch that did not happen, or handed over by the
    // process before this one.
    for d in bridge.inner.busy.take_deferred(session) {
        match d.kind {
            DeferredKind::Wake if usable => lanes.send(d.data),
            DeferredKind::Reset => {
                if let Some(r) = &resets {
                    r.send(d.data);
                }
            }
            // No wake channel now: kept for a round that has one.
            DeferredKind::Wake => bridge.inner.busy.restore(vec![d]),
        }
    }
    // When this stream opened, by the server's clock (its `Date` header, to the second):
    // what a reconnect reconciles from if the stream ends before its first position. Never
    // this machine's clock, which may run ahead of the server's; with no `Date`, all
    // undelivered mail is asked about.
    let opened_ms = response
        .headers()
        .get(reqwest::header::DATE)
        .and_then(|v| v.to_str().ok())
        .and_then(http_date_ms)
        .unwrap_or(0);
    let _reading = bridge.inner.busy.reading();
    let mut parser = SseParser::default();
    let read = async {
        loop {
            let chunk = tokio::time::timeout(STREAM_IDLE, response.chunk())
                .await
                .map_err(|_| "wake stream went silent; reconnecting".to_string())?
                .map_err(|e| format!("wake stream dropped: {e}"))?;
            let Some(chunk) = chunk else {
                return Ok(());
            };
            for (event, data) in parser.push(&chunk) {
                // The whole replay arrived: a stream that drops from now on does not ask
                // for it again. One that drops before does, and skips what it already took.
                // Every event before the marker has been handed over by now (to a lane, a
                // reset worker or the deferred list, which all outlive this stream), since
                // events are taken one by one, in order, with no await in between.
                if event == REPLAY_DONE {
                    busy.replayed(session);
                    continue;
                }
                // The gap is older than the server keeps events: what it held is gone.
                // Durable state is what is left: the session's mail stays in its inbox for
                // the next turn (the hooks show it), and its tasks are unchanged.
                if event == REPLAY_GONE {
                    busy.replayed(session);
                    bridge.problem(
                        "wake stream: the server no longer has the events from before this \
                         stream reconnected or the bridge switched in place; wake-ups from \
                         that gap are lost, unread mail waits in the inbox for the next turn",
                    );
                    continue;
                }
                // Every event before this position has been taken (see `ReplayDone`).
                if event == CURSOR {
                    if let Some(at) = serde_json::from_str::<serde_json::Value>(&data)
                        .ok()
                        .and_then(|v| v.get("at")?.as_u64())
                    {
                        busy.cursor(session, at);
                    }
                    // Consulted only here or at a `Lagged`: not kept past the position.
                    let covering = std::mem::take(&mut mail_wakes);
                    if let Some(r) = reconcile.take() {
                        spawn_reconcile(bridge, lanes, session, r, covering);
                    }
                    continue;
                }
                // A wake or reset this process (or the one before it) already took: a
                // replay overlapping the live stream.
                if matches!(
                    event.as_str(),
                    "WakeRequested" | "AutonomyWakeRequested" | "ResetRequested"
                ) && let Some(id) = event_id(&data)
                    && !busy.saw(&id)
                {
                    continue;
                }
                match event.as_str() {
                    "WakeRequested" | "AutonomyWakeRequested" if usable => {
                        if event == "WakeRequested"
                            && let Ok(w) = serde_json::from_str::<WakeData>(&data)
                            && w.is_mail()
                        {
                            mail_wakes.push(w.id);
                        }
                        lanes.send(data);
                    }
                    // The server dropped events for this stream: a wake among them is not
                    // sent again, so reconcile from the last position now, as after a
                    // reconnect. One still owed (no position yet) runs at the first `Cursor`.
                    "Lagged" if usable && reconcile.is_none() => {
                        busy.reconnected(session, opened_ms);
                        if let Some(r) = busy.reconcile_for(session) {
                            let covering = std::mem::take(&mut mail_wakes);
                            spawn_reconcile(bridge, lanes, session, r, covering);
                        }
                    }
                    "WakeCancelled" => lanes.cancel(data),
                    "ResetRequested" => {
                        if let Some(r) = &resets {
                            r.send(data);
                        }
                    }
                    _ => {}
                }
            }
        }
    };
    let (ended, switched, polled) = tokio::select! {
        // An in-place switch: stop taking events, so none is cut off by the exec. Each one
        // read so far was handed to a lane (or deferred) synchronously. Looked at first, so
        // a stream that opened after the listeners were counted as stopped takes (or
        // cancels) nothing either.
        biased;
        () = bridge.inner.busy.switch_started() => (Ok(()), true, false),
        r = read => (r, false, false),
        () = adapter.closed() => {
            bridge.set_wake_channel(session, WakeChannel::None);
            (Ok(()), false, false)
        }
        // Re-read now (a resume from sleep, the safety poll): the stream ends like a
        // reconnect, so the next one replays and reconciles.
        Ok(()) = poll.changed() => (Ok(()), false, true),
    };
    // The next stream reconciles mail from this one's last position, and replays what was
    // published while no stream was open if it reconnects soon. A switch does both in the
    // next process instead.
    if !switched {
        busy.reconnected(session, opened_ms);
        busy.stream_ended(session);
    }
    // Wakes already taken off the stream are still delivered (or reported) by their lanes,
    // which do not hold up the next stream.
    ended.map(|()| polled)
}

/// The wakes a lane has taken but not yet reported, by the server's wake id. The same
/// request sent again (after a reconnect, say) while the first is still queued or held is
/// delivered once: the first one's report settles it. A new request is a new wake, even
/// with the same text.
#[derive(Clone)]
struct Pending {
    state: Arc<std::sync::Mutex<PendingState>>,
    changes: tokio::sync::watch::Sender<u64>,
}

#[derive(Default)]
struct PendingState {
    ids: std::collections::HashSet<String>,
    active: std::collections::HashSet<String>,
    cancelled: CancelledIds,
    settled_cleanup: CancelledIds,
    /// Recent wakes whose delivery reached the harness (`sent`).
    sent: CancelledIds,
    /// The last reconcile notice queued: while it waits, a later reconcile adopts it
    /// instead of queuing another, so a session has at most one outstanding.
    notice: Option<QueuedNotice>,
    /// The answer the last delivered reconcile notice announced.
    announced: Option<Announced>,
    /// Reconcile ids (and [`notice_key`]s) whose notice reached the harness: a later
    /// reconcile under the same id dedupes against these, never against notices only tried.
    notices_sent: CancelledIds,
}

/// A queued reconcile notice and what its delivery records: the reconcile ids (and
/// [`notice_key`]s) of every reconcile that queued or adopted it, and the answer the
/// latest one announces. Recorded by the delivery itself, so a reconcile replaced while
/// the notice was in flight cannot leave it unrecorded and have it sent again.
struct QueuedNotice {
    id: String,
    keys: Vec<String>,
    answer: Announced,
}

#[derive(Default)]
struct CancelledIds {
    ids: std::collections::HashSet<String>,
    order: std::collections::VecDeque<String>,
}

impl CancelledIds {
    fn insert(&mut self, id: String) {
        if self.ids.insert(id.clone()) {
            self.order.push_back(id);
        }
        while self.order.len() > CANCELLED_WAKE_CAPACITY {
            if let Some(oldest) = self.order.pop_front() {
                self.ids.remove(&oldest);
            }
        }
    }

    fn remove(&mut self, id: &str) -> bool {
        if self.ids.remove(id) {
            self.order.retain(|entry| entry != id);
            true
        } else {
            false
        }
    }
}

impl Default for Pending {
    fn default() -> Self {
        let (changes, _) = tokio::sync::watch::channel(0);
        Self {
            state: Default::default(),
            changes,
        }
    }
}

impl Pending {
    /// What an in-place switch carries over (`reexec::WakeBook`).
    fn book(&self) -> crate::bridge::reexec::WakeBook {
        let state = self.state.lock().expect("pending lock");
        crate::bridge::reexec::WakeBook {
            settled_cleanup: state.settled_cleanup.order.iter().cloned().collect(),
            cancelled: state.cancelled.order.iter().cloned().collect(),
            cursor: None,
            unsettled: None,
        }
    }

    /// Starts from the book the process before this one left.
    fn seed(&self, book: &crate::bridge::reexec::WakeBook) {
        let mut state = self.state.lock().expect("pending lock");
        for id in &book.settled_cleanup {
            state.settled_cleanup.insert(id.clone());
        }
        for id in &book.cancelled {
            state.cancelled.insert(id.clone());
        }
    }

    fn insert(&self, id: String) -> bool {
        let mut state = self.state.lock().expect("pending lock");
        if state.ids.contains(&id) {
            // A duplicate request must not consume a cancel intended for the in-flight
            // original. That cancellation remains sticky until the original exits.
            return false;
        }
        if state.cancelled.remove(&id) {
            return false;
        }
        state.ids.insert(id)
    }

    /// Returns true only when a finished delivery may have left an external prompt queued.
    fn cancel(&self, id: &str) -> bool {
        let mut state = self.state.lock().expect("pending lock");
        state.cancelled.insert(id.to_string());
        self.changes
            .send_modify(|version| *version = version.wrapping_add(1));
        let cancel_now = !state.active.contains(id) && state.settled_cleanup.ids.contains(id);
        if cancel_now {
            state.cancelled.remove(id);
            state.settled_cleanup.remove(id);
        }
        cancel_now
    }

    fn begin(&self, id: &str) {
        self.state
            .lock()
            .expect("pending lock")
            .active
            .insert(id.to_string());
    }

    /// Marks a delivery as settled. Returns true if cancellation raced its completion,
    /// so the adapter needs a final cleanup after submission has finished.
    /// Settles the wake and returns whether a cancellation requires adapter cleanup.
    fn finish(&self, id: &str, cleanup_possible: bool) -> bool {
        let mut state = self.state.lock().expect("pending lock");
        state.active.remove(id);
        state.ids.remove(id);
        if cleanup_possible {
            state.settled_cleanup.insert(id.to_string());
        } else {
            state.settled_cleanup.remove(id);
        }
        let cancelled = state.cancelled.ids.contains(id);
        state.cancelled.remove(id);
        if cancelled && cleanup_possible {
            state.settled_cleanup.remove(id);
        }
        cancelled && cleanup_possible
    }

    /// Records that wake `id` reached the harness; before [`Pending::finish`].
    fn mark_sent(&self, id: &str) {
        let mut state = self.state.lock().expect("pending lock");
        state.sent.insert(id.to_string());
        if let Some(notice) = state.notice.take_if(|n| n.id == id) {
            for key in notice.keys {
                state.notices_sent.insert(key);
            }
            state.announced = Some(notice.answer);
        }
    }

    /// The answer the last delivered reconcile notice announced.
    fn announced(&self) -> Option<Announced> {
        self.state.lock().expect("pending lock").announced.clone()
    }

    /// Whether a notice for reconcile id (or [`notice_key`]) `key` reached the harness.
    fn notice_delivered(&self, key: &str) -> bool {
        self.state
            .lock()
            .expect("pending lock")
            .notices_sent
            .ids
            .contains(key)
    }

    /// The reconcile notice still queued or being delivered, if any: it announces `answer`
    /// too, and its delivery records `keys` as sent.
    fn adopt_notice(&self, keys: Vec<String>, answer: Announced) -> Option<String> {
        let mut state = self.state.lock().expect("pending lock");
        let state = &mut *state;
        let notice = state
            .notice
            .as_mut()
            .filter(|n| state.ids.contains(&n.id))?;
        notice.keys.extend(keys);
        notice.answer = answer;
        Some(notice.id.clone())
    }

    /// Records `id` as the reconcile notice about to be queued.
    fn set_notice(&self, id: &str, keys: Vec<String>, answer: Announced) {
        self.state.lock().expect("pending lock").notice = Some(QueuedNotice {
            id: id.to_string(),
            keys,
            answer,
        });
    }

    /// `None` while wake `id` is queued or being delivered; then whether it reached the
    /// harness.
    fn delivered(&self, id: &str) -> Option<bool> {
        let state = self.state.lock().expect("pending lock");
        (!state.ids.contains(id)).then(|| state.sent.ids.contains(id))
    }

    fn is_cancelled(&self, id: &str) -> bool {
        self.state
            .lock()
            .expect("pending lock")
            .cancelled
            .ids
            .contains(id)
    }

    async fn wait_cancelled(&self, id: &str) {
        let mut changes = self.changes.subscribe();
        loop {
            if self.is_cancelled(id) {
                return;
            }
            if changes.changed().await.is_err() {
                return;
            }
        }
    }
}

/// A session's wakes are handled off the stream's task, in two lanes, each one at a time
/// and in order: a controller adapter may hold a wake that may not steer until the turn
/// ends (up to 15 minutes), so wakes that may steer have their own lane and go ahead of it.
/// One lane each means at most one steer in flight per session. The lanes live as long as
/// the listener, so no held wake delays the stream's reconnect.
#[derive(Clone)]
struct Lanes {
    steer: tokio::sync::mpsc::UnboundedSender<(String, BusyGuard)>,
    idle: tokio::sync::mpsc::UnboundedSender<(String, BusyGuard)>,
    pending: Pending,
    http: reqwest::Client,
    session: SessionId,
    bridge: Bridge,
    adapter: Arc<dyn WakeAdapter>,
}

impl Lanes {
    fn new(
        bridge: &Bridge,
        adapter: &Arc<dyn WakeAdapter>,
        session: SessionId,
        http: &reqwest::Client,
    ) -> Self {
        let pending = Pending::default();
        // What these lanes remember of ids lives on across an in-place switch (`reexec`).
        let reader = pending.clone();
        let book = bridge
            .inner
            .busy
            .track_wakes(session, Arc::new(move || reader.book()));
        pending.seed(&book);
        Self {
            steer: lane(bridge, adapter, session, http, &pending),
            idle: lane(bridge, adapter, session, http, &pending),
            pending,
            http: http.clone(),
            session,
            bridge: bridge.clone(),
            adapter: adapter.clone(),
        }
    }

    fn http(&self) -> &reqwest::Client {
        &self.http
    }

    /// Queues one `WakeRequested` payload on its lane, unless the same wake is already
    /// queued or in flight. An unreadable payload still goes to a lane, which reports it.
    /// During an in-place switch (`reexec`) it is deferred instead, never started, and
    /// delivered by the process that runs next.
    fn send(&self, data: String) {
        // Queued or delivering, an admitted wake holds off a switch.
        let Some((data, busy)) =
            self.bridge
                .inner
                .busy
                .admit(self.session, DeferredKind::Wake, data)
        else {
            return;
        };
        let wake = serde_json::from_str::<WakeData>(&data).ok();
        if let Some(id) = wake.as_ref().and_then(|w| w.id.clone())
            && !self.pending.insert(id)
        {
            return;
        }
        let lane = if wake.is_some_and(|w| w.steer_ok) {
            &self.steer
        } else {
            &self.idle
        };
        let _ = lane.send((data, busy));
    }

    /// Cancels a queued or in-flight wake, if the id belongs to this session's lanes.
    fn cancel(&self, data: String) {
        let Ok(cancel) = serde_json::from_str::<WakeCancelData>(&data) else {
            return;
        };
        if cancel.session == self.session {
            let cancel_now = self.pending.cancel(&cancel.id);
            if cancel_now {
                // The id has left the book an in-place switch carries over, so the cleanup
                // holds off the exec until it is done (`reexec`).
                let busy = self.bridge.inner.busy.hold();
                let (bridge, adapter, id) = (self.bridge.clone(), self.adapter.clone(), cancel.id);
                tokio::spawn(async move {
                    let _busy = busy;
                    if let Err(reason) = adapter.cancel_delivery(&id).await {
                        bridge.problem(&format!("wake cancellation: {reason}"));
                    }
                });
            }
        }
    }
}

/// One delivery lane: a worker that handles the wakes sent to it one at a time, in order,
/// until every sender is gone.
fn lane(
    bridge: &Bridge,
    adapter: &Arc<dyn WakeAdapter>,
    session: SessionId,
    http: &reqwest::Client,
    pending: &Pending,
) -> tokio::sync::mpsc::UnboundedSender<(String, BusyGuard)> {
    let (queue, mut work) = tokio::sync::mpsc::unbounded_channel::<(String, BusyGuard)>();
    let (bridge, adapter, http, pending) = (
        bridge.clone(),
        adapter.clone(),
        http.clone(),
        pending.clone(),
    );
    tokio::spawn(async move {
        while let Some((data, _busy)) = work.recv().await {
            let id = serde_json::from_str::<WakeData>(&data)
                .ok()
                .and_then(|wake| wake.id);
            if let Some(id) = id.as_deref() {
                pending.begin(id);
            }
            let one = AssertUnwindSafe(handle(
                &bridge,
                adapter.as_ref(),
                session,
                &http,
                &data,
                &pending,
            ))
            .catch_unwind()
            .await;
            let (cleanup_possible, sent) = match one {
                Ok(handled) => handled,
                Err(_) => {
                    bridge.problem("a wake failed unexpectedly; continuing");
                    (false, false)
                }
            };
            if sent && let Some(id) = id.as_deref() {
                pending.mark_sent(id);
            }
            // Reported (or given up on): the same wake sent again is a new one.
            if let Some(id) = id
                && pending.finish(&id, cleanup_possible)
                && let Err(reason) = adapter.cancel_delivery(&id).await
            {
                bridge.problem(&format!("wake cancellation: {reason}"));
            }
        }
    });
    queue
}

/// Delivers one `WakeRequested` through the adapter and reports the outcome. Returns
/// whether a cancel would still need the adapter's cleanup, and whether it was sent.
async fn handle(
    bridge: &Bridge,
    adapter: &dyn WakeAdapter,
    session: SessionId,
    http: &reqwest::Client,
    data: &str,
    pending: &Pending,
) -> (bool, bool) {
    let Ok(wake) = serde_json::from_str::<WakeData>(data) else {
        bridge.problem("a wake event could not be read; ignoring it");
        return (false, false);
    };
    // The server only sends a session its own wakes; this guards a confused one.
    if wake.session != session {
        return (false, false);
    }
    if let Some(id) = wake.id.as_deref()
        && pending.is_cancelled(id)
    {
        return (false, false);
    }
    let autonomy = matches!(
        wake.trigger,
        WakeTrigger::AutonomyResume | WakeTrigger::AutonomyPickup | WakeTrigger::AutonomyChain
    );
    if autonomy && wake.id.is_none() {
        bridge.problem("an autonomy wake had no id; ignoring it");
        return (false, false);
    }
    let mut delivery = match wake.id.clone() {
        Some(id) => Delivery::with_id(id, wake.text, wake.task, wake.steer_ok),
        None => Delivery::new(wake.text, wake.task, wake.steer_ok),
    };
    delivery.model = wake.model;
    let validity = DeliveryValidity {
        bridge,
        http,
        session: wake.session,
        id: wake.id.as_deref(),
        autonomy,
        pending,
    };
    let limit = adapter.guarded_timeout(&validity);
    let perform = async {
        let result =
            tokio::time::timeout(limit, adapter.deliver_guarded(&delivery, &validity)).await;
        match result {
            Ok(outcome) => outcome,
            Err(_) => Some(PokeOutcome::Failed(format!(
                "the wake did not finish within {} s",
                limit.as_secs()
            ))),
        }
    };
    let outcome = perform.await;
    let Some(outcome) = outcome else {
        return (false, false);
    };
    let cleanup_possible = matches!(outcome, PokeOutcome::Sent | PokeOutcome::Failed(_));
    let sent = outcome == PokeOutcome::Sent;
    // The server routed no wake for a reconcile's notice: nothing to report.
    if wake.reconcile {
        return (cleanup_possible, sent);
    }
    let (name, detail) = match outcome {
        PokeOutcome::Sent => ("sent", None),
        PokeOutcome::Held(d) => ("held", Some(d)),
        PokeOutcome::Refused(d) => ("refused", Some(d)),
        PokeOutcome::Failed(d) => ("failed", Some(d)),
    };
    let detail = detail.map(|d| d.chars().take(DETAIL_MAX).collect::<String>());
    let body = json!({
        "session_id": wake.session,
        "task_id": wake.task,
        "outcome": name,
        "detail": detail,
    });
    match bridge.post(http, "wake/result", body).await {
        Ok(()) => {}
        Err(Rejected::NotFound) => bridge.problem("wake result: the server has no such route"),
        Err(Rejected::Other(reason)) => bridge.problem(&reason),
    }
    (cleanup_possible, sent)
}

struct DeliveryValidity<'a> {
    bridge: &'a Bridge,
    http: &'a reqwest::Client,
    session: SessionId,
    id: Option<&'a str>,
    autonomy: bool,
    pending: &'a Pending,
}

#[async_trait]
impl WakeValidity for DeliveryValidity<'_> {
    async fn is_valid(&self) -> bool {
        if let Some(id) = self.id
            && self.pending.is_cancelled(id)
        {
            return false;
        }
        if !self.autonomy {
            return true;
        }
        let Some(id) = self.id else {
            return false;
        };
        match self.bridge.validate_wake(self.http, self.session, id).await {
            Ok(valid) => valid,
            Err(Rejected::NotFound) => {
                self.bridge
                    .problem("wake validation: the server has no such route");
                false
            }
            Err(Rejected::Other(reason)) => {
                self.bridge.problem(&reason);
                false
            }
        }
    }

    async fn cancelled(&self) {
        if let Some(id) = self.id {
            self.pending.wait_cancelled(id).await;
        } else {
            std::future::pending::<()>().await;
        }
    }

    fn autonomy(&self) -> bool {
        self.autonomy
    }
}

/// A cancellation for one session's wake delivery lane.
#[derive(Debug, Deserialize)]
struct WakeCancelData {
    session: SessionId,
    id: String,
}

/// What a `ResetRequested` event carries (session handoff).
#[derive(Debug, Deserialize)]
struct ResetData {
    session: SessionId,
    handoff: crate::domain::HandoffId,
    driver: crate::domain::PaneDriver,
    #[serde(default)]
    expect: Option<String>,
    id: String,
}

/// Pane resets, one at a time, each request once (by its id). Lives for one stream round;
/// a reset in flight keeps running when the stream reconnects.
struct Resets {
    queue: tokio::sync::mpsc::UnboundedSender<(String, BusyGuard)>,
    busy: crate::bridge::reexec::Busy,
    session: SessionId,
}

impl Resets {
    fn new(bridge: &Bridge, session: SessionId, http: &reqwest::Client) -> Self {
        let (queue, mut work) = tokio::sync::mpsc::unbounded_channel::<(String, BusyGuard)>();
        let busy = bridge.inner.busy.clone();
        let (bridge, http) = (bridge.clone(), http.clone());
        tokio::spawn(async move {
            let mut done = std::collections::HashSet::new();
            while let Some((data, _busy)) = work.recv().await {
                let Ok(r) = serde_json::from_str::<ResetData>(&data) else {
                    bridge.problem("a reset event could not be read; ignoring it");
                    continue;
                };
                // Only this session's resets, each once.
                if r.session != session || !done.insert(r.id.clone()) {
                    continue;
                }
                let one = AssertUnwindSafe(reset(&bridge, &http, &r))
                    .catch_unwind()
                    .await;
                if one.is_err() {
                    bridge.problem("a reset failed unexpectedly; continuing");
                }
            }
        });
        Self {
            queue,
            busy,
            session,
        }
    }

    /// Queues one reset, or defers it during an in-place switch (`reexec`).
    fn send(&self, data: String) {
        if let Some(admitted) = self.busy.admit(self.session, DeferredKind::Reset, data) {
            let _ = self.queue.send(admitted);
        }
    }
}

/// The bridge's last check before typing: `POST /v1/handoff/reset` with `ready` answers
/// 204 while the server still wants the reset, else 409. Any other answer is a no.
struct StillWanted<'a> {
    bridge: &'a Bridge,
    http: &'a reqwest::Client,
    r: &'a ResetData,
}

#[async_trait]
impl crate::bridge::drivers::Authorize for StillWanted<'_> {
    async fn still_wanted(&self) -> bool {
        let body = json!({
            "session_id": self.r.session,
            "handoff_id": self.r.handoff,
            "outcome": "ready",
        });
        self.bridge
            .post(self.http, "handoff/reset", body)
            .await
            .is_ok()
    }
}

/// Runs one reset through this pane's driver and reports it. Nothing is typed unless the
/// pane verified as holding this session and went idle; any doubt is a refusal, and the
/// server asks the human to type `/clear` instead. A Codex pane also gets the fixed
/// follow-up prompt after the clear (`text::clear_follow_up`).
async fn reset(bridge: &Bridge, http: &reqwest::Client, r: &ResetData) {
    use crate::bridge::drivers::{IDLE_WAIT, ResetOutcome, run_reset};
    let outcome = match bridge.pane_driver() {
        None => ResetOutcome::Refused("no pane driver here".into()),
        Some(d) if d.kind() != r.driver => ResetOutcome::Refused(format!(
            "this session runs in {}, not {}",
            d.kind(),
            r.driver
        )),
        Some(d) => {
            let ask = StillWanted { bridge, http, r };
            let follow_up =
                crate::shared::handoff_text::clear_follow_up(&bridge.inner.config.harness);
            run_reset(d.as_ref(), r.expect.as_deref(), IDLE_WAIT, &ask, follow_up).await
        }
    };
    let (name, detail) = outcome.report();
    let body = json!({
        "session_id": r.session,
        "handoff_id": r.handoff,
        "outcome": name,
        "detail": detail,
    });
    match bridge.post(http, "handoff/reset", body).await {
        Ok(()) => {}
        Err(Rejected::NotFound) => bridge.problem("handoff reset: the server has no such route"),
        Err(Rejected::Other(reason)) => bridge.problem(&reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_http_date_reads_as_server_unix_ms() {
        assert_eq!(
            http_date_ms("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777_000)
        );
        assert_eq!(http_date_ms("yesterday"), None);
    }

    #[test]
    fn a_wake_id_reads_as_when_the_server_made_it() {
        let id = uuid::Builder::from_unix_timestamp_millis(1_700_000_000_123, &[9; 10]).into_uuid();
        assert_eq!(wake_made_ms(&format!("wake-{id}")), Some(1_700_000_000_123));
        assert_eq!(wake_made_ms("wake-mail"), None);
        assert_eq!(wake_made_ms(&id.to_string()), None);
    }

    #[test]
    fn cancellation_survives_duplicate_request_until_original_exits() {
        let pending = Pending::default();
        assert!(pending.insert("wake-1".into()));
        pending.cancel("wake-1");
        assert!(!pending.insert("wake-1".into()));
        assert!(pending.is_cancelled("wake-1"));
        pending.begin("wake-1");
        assert!(!pending.finish("wake-1", false));
        assert!(!pending.is_cancelled("wake-1"));
    }

    #[test]
    fn queued_cancellation_does_not_request_external_cleanup() {
        let pending = Pending::default();
        assert!(pending.insert("wake-1".into()));
        assert!(!pending.cancel("wake-1"));
        pending.begin("wake-1");
        assert!(!pending.finish("wake-1", false));
    }

    #[test]
    fn a_switch_keeps_what_the_lanes_remember() {
        use crate::bridge::reexec::{Busy, WakeBook};
        let session = SessionId::new();
        // The old process: one delivery that may have left a prompt queued, and one cancel
        // that came before its wake.
        let old = Pending::default();
        assert!(old.insert("wake-2".into()));
        old.begin("wake-2");
        assert!(!old.finish("wake-2", true));
        assert!(!old.cancel("wake-3"));
        let old_busy = Busy::default();
        let reader = old.clone();
        old_busy.track_wakes(session, std::sync::Arc::new(move || reader.book()));
        let books = old_busy.wake_books();
        assert_eq!(
            books,
            [(
                session,
                WakeBook {
                    settled_cleanup: vec!["wake-2".into()],
                    cancelled: vec!["wake-3".into()],
                    cursor: None,
                    unsettled: None,
                }
            )]
        );
        let books: Vec<(SessionId, WakeBook)> =
            serde_json::from_value(serde_json::to_value(&books).unwrap()).unwrap();

        // The new process: its lanes start from that book.
        let busy = Busy::default();
        busy.restore_wake_books(books);
        let new = Pending::default();
        let reader = new.clone();
        new.seed(&busy.track_wakes(session, std::sync::Arc::new(move || reader.book())));
        assert!(
            new.cancel("wake-2"),
            "a late cancel still cleans up the queued prompt"
        );
        assert!(
            !new.insert("wake-3".into()),
            "a wake cancelled before it arrived stays dropped"
        );
        assert_eq!(
            busy.track_wakes(SessionId::new(), std::sync::Arc::new(WakeBook::default)),
            WakeBook::default()
        );
    }

    /// An adapter whose external cancellation runs until `release` is notified.
    struct SlowCancel {
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    #[async_trait]
    impl WakeAdapter for SlowCancel {
        fn channel(&self) -> WakeChannel {
            WakeChannel::None
        }
        async fn check(&self) -> bool {
            true
        }
        async fn turn_state(&self) -> Option<TurnState> {
            None
        }
        async fn poke(&self, _text: &str) -> PokeOutcome {
            PokeOutcome::Failed("stub".into())
        }
        async fn cancel_delivery(&self, _id: &str) -> Result<(), String> {
            self.started.notify_one();
            self.release.notified().await;
            Ok(())
        }
    }

    // A cancel that arrives after its delivery settled has already left the book a switch
    // carries over when its cleanup starts, so the cleanup holds off the switch until done.
    #[tokio::test]
    async fn a_late_cancellations_cleanup_holds_off_a_switch() {
        let home = std::env::temp_dir().join(format!("axl-wake-cancel-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(home.join(".axl")).unwrap();
        let env = super::super::project::Env::from_pairs([("HOME", home.to_str().unwrap())]);
        let bridge = Bridge::new(crate::bridge::Config::resolve("opencode", &home, &env));
        let session = SessionId::new();
        let slow = Arc::new(SlowCancel {
            started: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let adapter: Arc<dyn WakeAdapter> = slow.clone();
        let lanes = Lanes::new(&bridge, &adapter, session, &reqwest::Client::new());
        assert!(lanes.pending.insert("wake-1".into()));
        lanes.pending.begin("wake-1");
        assert!(!lanes.pending.finish("wake-1", true));

        lanes.cancel(json!({"session": session, "id": "wake-1"}).to_string());
        let busy = &bridge.inner.busy;
        assert!(!busy.idle(), "the cleanup counts as busy from the start");
        assert!(!busy.begin_switch(), "no switch while it runs");
        slow.started.notified().await;
        assert!(
            busy.wake_books().is_empty(),
            "the id is no longer in the book"
        );
        assert!(!busy.idle());
        slow.release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !busy.idle() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("idle once the cleanup is done");
        assert!(busy.begin_switch());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn late_cancellation_requests_cleanup_only_for_possible_submissions() {
        let pending = Pending::default();
        assert!(pending.insert("wake-1".into()));
        pending.begin("wake-1");
        assert!(!pending.finish("wake-1", false));
        assert!(!pending.cancel("wake-1"));

        assert!(pending.insert("wake-2".into()));
        pending.begin("wake-2");
        assert!(!pending.finish("wake-2", true));
        assert!(pending.cancel("wake-2"));
        assert!(!pending.cancel("wake-2"));
    }

    #[test]
    fn version_finds_the_first_triple() {
        assert_eq!(Version::find("codex-cli 0.172.0"), Some(Version(0, 172, 0)));
        assert_eq!(Version::find("v2.1"), Some(Version(2, 1, 0)));
        assert_eq!(Version::find("codex"), None);
    }

    #[test]
    fn gate_is_a_minimum_only() {
        let min = Version(0, 147, 0);
        assert!(Gate::check(Some(Version(0, 147, 0)), min).supported());
        assert!(Gate::check(Some(Version(9, 0, 0)), min).supported());
        assert!(!Gate::check(Some(Version(0, 146, 9)), min).supported());
        assert!(!Gate::check(None, min).supported());
        assert!(Gate::ProbeFailed("x".into()).reason().is_some());
    }
}
