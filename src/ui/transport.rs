//! How the UI moves between pages and keeps the top bar live (UI rework phase 2,
//! docs/superpowers/specs/2026-12-11-ui-rework-design.md §A.2).
//!
//! - **Boosted navigation.** The shell's `<body hx-boost="true">` turns links and forms into
//!   htmx requests carrying `HX-Boosted`. Such a GET renders only the page's `<main
//!   id="main">` and `<title>` (see [`Shell`](super::components::Shell)), with no top bar and
//!   no pulse; [`finish_boosted`] tells htmx to swap it into `#main`. A history restore
//!   (`HX-History-Restore-Request`) and every non-htmx request get the full page, so deep
//!   links, reloads and no-JS keep working.
//! - **Item actions.** A per-item button (Ack, Snooze, Dismiss, Archive) posts with
//!   `hx-post`; [`is_item_request`] tells its handler to answer with an empty `200` that
//!   removes the item in place instead of the no-JS `303` back to the page.
//! - **The pushed top bar.** [`PulseHub`] computes the pulse counts and the Needs you
//!   strip's summary once per burst of events, for every open tab together, and hands the
//!   rendered fragments to each `/ui/live` stream as the `pulse` and `needs-strip` events,
//!   plus `needs-changed` when a card came, went or changed (the Needs you page re-fetches
//!   on it). The same [`Snapshot`] answers every other request for the counts while no event
//!   has come in since ([`snapshot`]): the top bar of a full page, the strip, an item
//!   action's out-of-band counts.
//!   A request that uses the counts keeps the hub computing them for
//!   [`PULSE_WARM_FOR`] after it, tab or no tab, so the next full page reads them too. A
//!   change that publishes no event shows at once when its handler calls
//!   [`PulseHub::invalidate`], and on the first full page after any owner write (the session
//!   middleware's one-shot `_wrote` cookie); anything else time-driven within
//!   [`PULSE_SAFETY`].
//! - **Live counters.** Every count on a page has a stable id (`components/counters.html`).
//!   An item action answers with its page's counters out of band ([`answer_item_with_counters`]),
//!   and a hidden sink on each page re-fetches them on every pushed pulse ([`counters`]), so a
//!   region held back by a draft (`data-keep-drafts`) never shows stale counts.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use askama::Template;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tokio::sync::{Notify, watch};
use tokio::time::{Duration, Instant};

use crate::domain::ProjectId;
use crate::events::Event;
use crate::http::AppState;
use crate::ui::SessionCtx;
use crate::ui::needs::{Class, Need, Needs, NeedsCount, NeedsFragment};
use crate::ui::views::{Frames, Labels, PING, Pulse, PulseFragment, UiResult, pulse_with};

/// At most one pulse computation per this long, however many events arrive.
pub const PULSE_MIN_GAP: Duration = Duration::from_secs(1);
/// With tabs open and no event, the pulse is still recomputed this often (the live count
/// follows heartbeats, which publish no event).
pub const PULSE_SAFETY: Duration = Duration::from_secs(30);
/// After a request last used the shared counts, the hub keeps them current this long even
/// with no tab open, so the next full page reads them instead of computing its own.
pub const PULSE_WARM_FOR: Duration = Duration::from_secs(5 * 60);

fn has(headers: &HeaderMap, name: &str) -> bool {
    headers.contains_key(name)
}

/// A boosted page GET that is not a history restore: render only the content.
pub fn wants_content_only(headers: &HeaderMap, method: &Method) -> bool {
    matches!(*method, Method::GET | Method::HEAD)
        && has(headers, "hx-request")
        && has(headers, "hx-boosted")
        && !has(headers, "hx-history-restore-request")
}

/// What [`finish_boosted`] needs to know about the request.
#[derive(Clone, Copy, Debug)]
pub struct BoostFlags {
    boosted: bool,
    get: bool,
}

impl BoostFlags {
    pub fn of(headers: &HeaderMap, method: &Method) -> Self {
        Self {
            boosted: has(headers, "hx-request")
                && has(headers, "hx-boosted")
                && !has(headers, "hx-history-restore-request"),
            get: matches!(*method, Method::GET | Method::HEAD),
        }
    }
}

/// For a boosted request's HTML answer: swap `#main` (selected from a content-only or a
/// full page alike, `<title>` and out-of-band pieces included) and scroll to the top. An
/// error page is sent as `200` so htmx shows it rather than dropping it. A POST that was
/// not redirected (a form error) is not pushed into history, so Back never re-requests a
/// POST URL with GET. A boosted GET may be reused by the preload extension for a few
/// seconds, keyed by the page it was requested from (`HX-Current-URL`), so the GET that
/// follows an action on that page is never served from the cache.
pub fn finish_boosted(res: &mut Response, flags: BoostFlags) {
    if !flags.boosted {
        return;
    }
    let is_html = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("text/html"));
    if !is_html {
        return;
    }
    let status = res.status();
    if status.is_client_error() || status.is_server_error() {
        *res.status_mut() = StatusCode::OK;
    }
    let h = res.headers_mut();
    h.insert("hx-retarget", HeaderValue::from_static("#main"));
    h.insert("hx-reselect", HeaderValue::from_static("#main"));
    h.insert(
        "hx-reswap",
        HeaderValue::from_static("outerHTML show:window:top"),
    );
    if !flags.get {
        h.insert("hx-push-url", HeaderValue::from_static("false"));
    } else if status.is_success() {
        h.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, max-age=5"),
        );
        h.insert(
            header::VARY,
            HeaderValue::from_static(
                "HX-Request, HX-Boosted, HX-History-Restore-Request, HX-Current-URL",
            ),
        );
    }
}

/// An `hx-post` from a per-item button (not a boosted form): answer in place.
pub fn is_item_request(headers: &HeaderMap) -> bool {
    has(headers, "hx-request") && !has(headers, "hx-boosted")
}

/// An item action that failed: nothing is swapped and the reason shows as a toast.
pub fn item_refused(why: &str) -> Response {
    let trigger = serde_json::json!({ "toast": { "text": why, "tone": "warn" } }).to_string();
    let mut res = StatusCode::OK.into_response();
    let h = res.headers_mut();
    h.insert("hx-reswap", HeaderValue::from_static("none"));
    if let Ok(v) = HeaderValue::from_str(&trigger) {
        h.insert("hx-trigger", v);
    }
    res
}

/// The rendered fragments every tab receives after a burst of events.
pub type Push = Arc<Frames>;

/// One computation of the top bar's counts and the Needs you strip, shared by every tab
/// and request until an event (or a hide) makes it stale.
pub struct Snapshot {
    pub pulse: Pulse,
    pub needs: NeedsCount,
    /// The cards themselves (every project, without a viewer's token): Home's Needs you and
    /// Stuck sections pick from them instead of building Needs you again.
    pub cards: Needs,
    /// The strip's summary (`needs-strip`), the same for every viewer.
    pub strip: String,
    /// The human inbox's unread count (Activity's "N unread"), so the counters sink answers
    /// without a store read.
    pub unread: u32,
    /// `EventBus::published` and the hub's own generation when the computation began.
    published: u64,
    generation: u64,
    at: Instant,
    clock_at: time::OffsetDateTime,
}

impl Snapshot {
    /// The frames a tab receives: `pulse` and `needs-strip`.
    fn frames(&self) -> UiResult<Frames> {
        let pulse = PulseFragment {
            p: self.pulse.clone(),
            oob: true,
        }
        .render()?
        .replace(['\r', '\n'], " ");
        Ok(vec![
            ("pulse".into(), pulse),
            ("needs-strip".into(), self.strip.clone()),
        ])
    }
}

/// One computation of the top bar's counts (and the Needs you strip's summary) per burst
/// of events, shared by every `/ui/live` stream. Started by the first stream.
pub struct PulseHub {
    tx: watch::Sender<Option<Push>>,
    kick: Notify,
    /// The last push is older than the last event (or there was none yet).
    stale: AtomicBool,
    started: AtomicBool,
    /// When a request last used the shared counts (`snapshot_with`): the hub keeps them
    /// current for `Timing::pulse_warm_for` after it, tab or no tab.
    wanted: Mutex<Option<Instant>>,
    /// The latest computation, by the hub or on demand (`snapshot`).
    latest: Mutex<Option<Arc<Snapshot>>>,
    /// Bumped by `invalidate`: a change that publishes no event (a hide).
    generation: AtomicU64,
    /// The on-demand computation in flight (`snapshot`), keyed by the event count and
    /// generation it began at: concurrent misses at the same key await it instead of each
    /// computing their own.
    flight: Mutex<Option<Flight>>,
    /// Held by the one computation running in this process (`compute_one`): a burst of
    /// events or requests waits for it instead of holding more pool connections.
    computing: tokio::sync::Mutex<()>,
}

/// One on-demand computation, shared by the requests that missed while it ran.
struct Flight {
    key: (u64, u64),
    cell: Arc<tokio::sync::OnceCell<Arc<Snapshot>>>,
}

impl Default for PulseHub {
    fn default() -> Self {
        let (tx, _) = watch::channel(None);
        Self {
            tx,
            kick: Notify::new(),
            stale: AtomicBool::new(true),
            started: AtomicBool::new(false),
            wanted: Mutex::new(None),
            latest: Mutex::new(None),
            generation: AtomicU64::new(0),
            flight: Mutex::new(None),
            computing: tokio::sync::Mutex::new(()),
        }
    }
}

impl PulseHub {
    /// A stream's subscription and the latest push to send it first (a reconnecting tab
    /// catches up without waiting for the next event).
    pub fn subscribe(&self, state: &AppState) -> (watch::Receiver<Option<Push>>, Option<Push>) {
        self.start(state);
        let rx = self.tx.subscribe();
        let current = rx.borrow().clone();
        if self.stale.load(Ordering::SeqCst) {
            self.kick.notify_one();
        }
        (rx, current)
    }

    fn start(&self, state: &AppState) {
        if !self.started.swap(true, Ordering::SeqCst) {
            tokio::spawn(run(state.clone()));
        }
    }

    /// Whether the hub keeps the snapshot current: a tab is open, or a request used the
    /// counts within `Timing::pulse_warm_for`.
    fn watched(&self, state: &AppState) -> bool {
        self.tx.receiver_count() > 0
            || self
                .wanted
                .lock()
                .ok()
                .and_then(|w| *w)
                .is_some_and(|at| at.elapsed() < state.timing.pulse_warm_for)
    }

    /// A request uses the shared counts: keep them warm (start the hub, and have it compute
    /// on the next event or `PULSE_SAFETY`). Off when `pulse_warm_for` is zero.
    fn want(&self, state: &AppState) {
        if state.timing.pulse_warm_for.is_zero() {
            return;
        }
        if let Ok(mut w) = self.wanted.lock() {
            *w = Some(Instant::now());
        }
        self.start(state);
    }

    /// A change Needs you shows that publishes no event (a snooze, a dismissal, undoing
    /// one): the shared counts are stale, and the open tabs get new ones now.
    pub fn invalidate(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.stale.store(true, Ordering::SeqCst);
        self.kick.notify_one();
    }

    /// The latest snapshot while nothing has changed since it began: no event published,
    /// no `invalidate`, and younger than `PULSE_SAFETY` by both the wall clock and the
    /// server's clock (grace periods, snoozes and live sessions follow time, not events).
    /// Only while the hub is watching (a tab is open, or a request used the counts within
    /// `Timing::pulse_warm_for`): it is then recomputing it on every event and every
    /// `PULSE_SAFETY`, so a change that publishes no event shows within that, as the pushed
    /// bar does. Otherwise every request computes its own.
    pub fn fresh(&self, state: &AppState) -> Option<Arc<Snapshot>> {
        if !self.watched(state) {
            return None;
        }
        let snap = self.latest.lock().ok()?.clone()?;
        let current = snap.published == state.bus.published()
            && snap.generation == self.generation.load(Ordering::SeqCst)
            && snap.at.elapsed() < PULSE_SAFETY
            && (state.clock.now() - snap.clock_at).unsigned_abs() < PULSE_SAFETY;
        current.then_some(snap)
    }

    fn keep(&self, snap: &Arc<Snapshot>) {
        if let Ok(mut latest) = self.latest.lock() {
            // Never replace a newer computation with an older one.
            let newer = latest.as_ref().is_none_or(|l| {
                (l.published, l.generation, l.at) <= (snap.published, snap.generation, snap.at)
            });
            if newer {
                *latest = Some(snap.clone());
            }
        }
    }
}

/// The shared counts: the latest snapshot while it is current (`PulseHub::fresh`), else a
/// new one (kept for the next request).
///
/// Single flight: requests that miss while a computation for the same events and generation
/// is running await that one (an event or `invalidate` meanwhile starts a new one). Only one
/// computation runs at a time (`compute_one`); a request that waited for another takes it if
/// that one began after the request and read its events. A computation finished before a
/// miss is not reused from here: the request gets one that was running when it arrived, or
/// began after, never an older one.
pub async fn snapshot(state: &AppState) -> UiResult<Arc<Snapshot>> {
    snapshot_with(state, None).await
}

/// A read of every project's live reservations made by a render, with the `(published,
/// generation)` stamp taken before it (`stamp`).
pub type StampedLive = ((u64, u64), Vec<crate::store::LiveReservation>);

/// What a snapshot computed now would be stamped with; take it before a read that
/// `snapshot_with` may reuse.
pub fn stamp(state: &AppState) -> (u64, u64) {
    (
        state.bus.published(),
        state.ui.pulse.generation.load(Ordering::SeqCst),
    )
}

/// `snapshot`, computed (if it must be) with `live`, a read of every project's live
/// reservations made by the caller's render, instead of reading them again. The read is
/// used only while nothing was published since its stamp: a snapshot is stamped as current
/// and shared, so it must not carry an older read.
pub async fn snapshot_with(state: &AppState, live: Option<StampedLive>) -> UiResult<Arc<Snapshot>> {
    let hub = &state.ui.pulse;
    // Checked before `want` stamps it: a request after a cold spell computes its own.
    let fresh = hub.fresh(state);
    hub.want(state);
    if let Some(snap) = fresh {
        return Ok(snap);
    }
    let key = (state.bus.published(), hub.generation.load(Ordering::SeqCst));
    let cell = {
        let mut flight = hub.flight.lock().expect("flight lock");
        match flight.as_ref() {
            Some(f) if f.key == key => f.cell.clone(),
            _ => {
                let cell = Arc::new(tokio::sync::OnceCell::new());
                *flight = Some(Flight {
                    key,
                    cell: cell.clone(),
                });
                cell
            }
        }
    };
    // A failed (or cancelled) computation leaves the cell empty: the next waiter computes.
    let snap = cell
        .get_or_try_init(|| compute_one(state, live, key, Some(Instant::now())))
        .await?
        .clone();
    let mut flight = hub.flight.lock().expect("flight lock");
    if flight.as_ref().is_some_and(|f| Arc::ptr_eq(&f.cell, &cell)) {
        *flight = None;
    }
    Ok(snap)
}

async fn run(state: AppState) {
    let hub = &state.ui.pulse;
    let mut rx = state.bus.subscribe();
    let shutdown = state.shutdown.clone();
    let mut last: Option<Instant> = None;
    // The cards of the last push: `needs-changed` compares against what the tabs have, not
    // against a request's own computation in between.
    let mut pushed: Option<NeedsCount> = None;
    loop {
        // Only the safety timer asks for a computation newer than the last one by time; an
        // event or a kick is answered by any computation that read every event so far.
        let timed = tokio::select! {
            received = rx.recv() => match received {
                // Any event: the burst is computed at most once a second anyway, so none
                // that might touch Needs you is missed. A snapshot another process published
                // replaces the one held here first.
                Ok(Event::AutonomyStatusChanged { snapshot_at }) => {
                    state.autonomy.seen_published(snapshot_at);
                    false
                }
                Ok(_) | Err(RecvError::Lagged(_)) => false,
                Err(RecvError::Closed) => return,
            },
            () = hub.kick.notified() => false,
            () = tokio::time::sleep(PULSE_SAFETY) => true,
            () = shutdown.wait() => return,
        };
        hub.stale.store(true, Ordering::SeqCst);
        // The first event after a quiet second is computed at once (an action's counts follow
        // it immediately); a burst waits out the gap and is computed once.
        if let Some(t) = last {
            tokio::select! {
                () = tokio::time::sleep_until(t + state.timing.pulse_min_gap) => {}
                () = shutdown.wait() => return,
            }
        }
        // Coalesce the burst. This receiver is the hub's own (a broadcast receiver has its
        // own cursor), so draining it takes nothing from the tabs' streams. Every drained
        // event was published after its write committed, and the computation below runs
        // after the drain, so it reads them all; an event published after the drain stays
        // queued and triggers the next round.
        loop {
            match rx.try_recv() {
                Ok(_) | Err(TryRecvError::Lagged(_)) => {}
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Closed) => return,
            }
        }
        if !hub.watched(&state) {
            // Nobody is watching: the next stream to open (or request) asks for a fresh one.
            continue;
        }
        last = Some(Instant::now());
        let computed = async {
            let since = timed.then(Instant::now);
            let snap = compute_one(&state, None, stamp(&state), since).await?;
            let mut frames = snap.frames()?;
            // The Needs you page re-fetches only when a card came, went or changed.
            if pushed.as_ref().is_some_and(|p| *p != snap.needs) {
                frames.push(("needs-changed".into(), PING.into()));
            }
            Ok::<_, crate::ui::views::UiError>((frames, snap.needs.clone()))
        }
        .await;
        match computed {
            Ok((frames, needs)) => {
                pushed = Some(needs);
                hub.stale.store(false, Ordering::SeqCst);
                hub.tx.send_replace(Some(Arc::new(frames)));
            }
            Err(e) => eprintln!("axl: ui pulse failed: {e}"),
        }
    }
}

/// `compute`, one at a time in this process, kept as the hub's latest. A caller that waited
/// takes the latest computation instead when it is stamped at least `key` (it read every
/// event the caller's would) and, with `since`, began at or after it.
async fn compute_one(
    state: &AppState,
    live: Option<StampedLive>,
    key: (u64, u64),
    since: Option<Instant>,
) -> UiResult<Arc<Snapshot>> {
    let hub = &state.ui.pulse;
    let _one = hub.computing.lock().await;
    let latest = hub.latest.lock().ok().and_then(|l| l.clone());
    let reusable =
        |l: &Arc<Snapshot>| (l.published, l.generation) >= key && since.is_none_or(|s| l.at >= s);
    if let Some(l) = latest.filter(reusable) {
        return Ok(l);
    }
    let snap = Arc::new(compute(state, live).await?);
    hub.keep(&snap);
    Ok(snap)
}

/// One computation of the top bar's counts (`pulse`, with the Needs you tab's count out
/// of band) and the strip's summary (`needs-strip`, rows loaded on open).
async fn compute(state: &AppState, live: Option<StampedLive>) -> UiResult<Snapshot> {
    let (published, generation) = stamp(state);
    let live = live
        .filter(|(at, _)| *at == (published, generation))
        .map(|(_, live)| live);
    let at = Instant::now();
    let clock_at = state.clock.now();
    let mut labels = Labels::load(&*state.store).await?.with_live(live);
    let needs = Needs::load(&state.needs_ctx(), &mut labels).await?;
    // The inbox's unread count and the Chat tab's, in one read.
    let counts = state.store.human_unread_counts().await?;
    let pulse = pulse_with(state, &mut labels, needs.len(), counts.chat).await?;
    let unread = u32::try_from(counts.open).unwrap_or(u32::MAX);
    let count = needs.count();
    let strip = NeedsFragment::summary(&needs)
        .render()?
        .replace(['\r', '\n'], " ");
    Ok(Snapshot {
        pulse,
        needs: count,
        cards: needs,
        strip,
        unread,
        published,
        generation,
        at,
        clock_at,
    })
}

// ---------------------------------------------------------------- live counters

/// What an item action changed in Needs you, applied to the shared snapshot so its answer
/// carries the counts it leaves without building the cards again.
#[derive(Clone, Copy, Debug)]
pub enum Change<'a> {
    /// Nothing (the counters sink, or an action that does not touch Needs you).
    None,
    /// The card `key` (of kind `need`) was snoozed (`snooze`) or dismissed.
    Hide {
        key: &'a str,
        need: Need,
        snooze: bool,
    },
    /// The snoozed or dismissed card `key` shows again.
    Unhide { key: &'a str },
    /// The card `key` (of kind `need`) is gone (a reply archived), with the human inbox's
    /// unread count as the action left it, when it counted it.
    Remove {
        key: &'a str,
        need: Need,
        unread: Option<u32>,
    },
}

/// The page a counters request comes from, read from htmx's `HX-Current-URL`, with its
/// `?project=` (`None`: absent; blank: All projects chosen explicitly).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CounterPage {
    Needs,
    Board,
    Activity,
    Home,
    Other,
}

/// The page the counters are for: `page` when the request names it (the sink's `page=`, an
/// action's `back`: a UI path that carries the scope the page was rendered in, which the
/// remembered scope may no longer be), else htmx's `HX-Current-URL`.
fn current_page(headers: &HeaderMap, page: Option<&str>) -> (CounterPage, Option<String>) {
    let url = match page.filter(|p| p.starts_with("/ui")) {
        Some(p) => p,
        None => headers
            .get("hx-current-url")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default(),
    };
    let path = url
        .split_once("://")
        .map_or(url, |(_, rest)| rest.find('/').map_or("", |i| &rest[i..]));
    let path = path.split('#').next().unwrap_or_default();
    let (page, query) = path.split_once('?').unwrap_or((path, ""));
    // Behind a proxy that mounts the UI under a prefix (`/axle/ui/needs`), the page is what
    // follows it.
    let page = match page.find("/ui/") {
        Some(i) => &page[i..],
        None if page.ends_with("/ui") => "/ui",
        None => page,
    };
    let page = match page.trim_end_matches('/') {
        "/ui" => CounterPage::Home,
        "/ui/needs" => CounterPage::Needs,
        "/ui/board" => CounterPage::Board,
        "/ui/activity" => CounterPage::Activity,
        _ => CounterPage::Other,
    };
    let project = serde_urlencoded::from_str::<Vec<(String, String)>>(query)
        .unwrap_or_default()
        .into_iter()
        .find_map(|(k, v)| (k == "project").then_some(v));
    (page, project)
}

/// The project key a page is scoped to, resolved from the snapshot's projects (no store
/// read): the URL's `?project=` (an id or a key; blank is All projects; an unknown one matches
/// no project), else the remembered scope. `None`: All projects.
fn scope_key(snap: &Snapshot, url: Option<&str>, remembered: Option<ProjectId>) -> Option<String> {
    let projects = &snap.pulse.projects;
    match url.map(str::trim) {
        Some("") => None,
        // A project no longer known keeps a scope of its own (only the cards about no
        // project), never All projects.
        Some(raw) => Some(
            projects
                .iter()
                .find(|p| p.key == raw || p.id.to_string() == raw)
                .map_or_else(|| raw.to_string(), |p| p.key.clone()),
        ),
        None => remembered
            .and_then(|id| projects.iter().find(|p| p.id == id))
            .map(|p| p.key.clone()),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shows {
    Shown,
    Snoozed,
    Dismissed,
}

#[derive(Clone, Copy)]
struct Row<'a> {
    key: &'a str,
    need: Need,
    decision: bool,
    project: Option<&'a str>,
    shows: Shows,
}

fn rows(snap: &Snapshot) -> Vec<Row<'_>> {
    fn row(c: &crate::ui::needs::NeedCard, shows: Shows) -> Row<'_> {
        Row {
            key: &c.key,
            need: c.need,
            decision: c.class == Class::Decision,
            project: c.project.as_ref().map(|p| p.key.as_str()),
            shows,
        }
    }
    let mut all: Vec<Row<'_>> = snap
        .cards
        .cards
        .iter()
        .map(|c| row(c, Shows::Shown))
        .collect();
    all.extend(
        snap.cards
            .snoozed
            .iter()
            .map(|h| row(&h.card, Shows::Snoozed)),
    );
    all.extend(
        snap.cards
            .dismissed
            .iter()
            .map(|h| row(&h.card, Shows::Dismissed)),
    );
    all
}

/// What a counters sink's page has (its hidden `data-counter` inputs).
#[derive(Clone, Copy)]
struct OnPage<'a> {
    /// The Needs you kinds whose group the page shows.
    kinds: &'a [String],
    /// The board's Needs you strip shows its count.
    strip: bool,
}

/// Every live counter, out of band.
#[derive(Template)]
#[template(path = "_counters.html")]
struct Counters {
    bar: Pulse,
    /// The Needs you page: each kind's count, then the Snoozed and Dismissed lists'.
    kinds: Vec<(String, usize)>,
    snoozed: Option<usize>,
    dismissed: Option<usize>,
    /// The board: the Needs you strip's count.
    strip: Option<usize>,
    /// Home: its Needs you count (the decisions in scope).
    home_needs: Option<usize>,
    /// Activity: For you's unread count.
    unread: Option<u32>,
}

/// The counters of the page the request comes from (`HX-Current-URL`), from `snap` with
/// `change` applied, each swapped out of band by its id: the top bar's counts and the Needs
/// you tab's count everywhere; each kind's count and the Snoozed and Dismissed counts on the
/// Needs you page; the strip's count on the board; Home's Needs you count; Activity's
/// unread count (the change's when it counted it, else the snapshot's). Only ids
/// the page has are sent (htmx reports an out-of-band element with no target as an error),
/// and nothing is read from the store.
fn counters_html(
    snap: &Snapshot,
    session: &SessionCtx,
    headers: &HeaderMap,
    page_url: Option<&str>,
    change: Change<'_>,
    on_page: Option<OnPage<'_>>,
) -> UiResult<String> {
    let (page, url_project) = current_page(headers, page_url);
    let scope = scope_key(snap, url_project.as_deref(), session.scope);
    let base = rows(snap);
    let mut after = base.clone();
    // The card the change is about, as `base` has it (the snapshot may already include it).
    let mut changed: Option<(Need, bool)> = None;
    let in_scope = |r: &Row<'_>| {
        scope
            .as_deref()
            .is_none_or(|k| r.project.is_none_or(|p| p == k))
    };
    match change {
        Change::None => {}
        Change::Hide { key, need, snooze } => {
            let to = if snooze {
                Shows::Snoozed
            } else {
                Shows::Dismissed
            };
            for r in after.iter_mut().filter(|r| r.key == key) {
                r.shows = to;
            }
            let seen = base.iter().find(|r| r.key == key).map(in_scope);
            changed = Some((need, seen.unwrap_or(true)));
        }
        Change::Unhide { key } => {
            for r in after.iter_mut().filter(|r| r.key == key) {
                r.shows = Shows::Shown;
            }
        }
        Change::Remove { key, need, .. } => {
            let seen = base.iter().find(|r| r.key == key).map(in_scope);
            after.retain(|r| r.key != key);
            changed = Some((need, seen.unwrap_or(true)));
        }
    }
    let shown = |rows: &[Row<'_>]| rows.iter().filter(|r| r.shows == Shows::Shown).count();
    let scoped = |rows: &[Row<'_>], f: &dyn Fn(&Row<'_>) -> bool| {
        rows.iter().filter(|r| in_scope(r) && f(r)).count()
    };
    let mut bar = snap.pulse.clone();
    bar.need = shown(&after);
    let mut out = Counters {
        bar,
        kinds: Vec::new(),
        snoozed: None,
        dismissed: None,
        strip: None,
        home_needs: None,
        unread: None,
    };
    match page {
        CounterPage::Needs => {
            // The kinds whose group the page shows: those with a card in scope before the
            // change, and the changed card's (its group held it). A kind that only now has a
            // card has no group yet; the page's re-fetch adds it.
            let mut kinds: Vec<Need> = Vec::new();
            for r in &base {
                if r.shows == Shows::Shown && in_scope(r) && !kinds.contains(&r.need) {
                    kinds.push(r.need);
                }
            }
            if let Some((need, true)) = changed
                && !kinds.contains(&need)
            {
                kinds.push(need);
            }
            let mut keys: Vec<String> = kinds.iter().map(|k| k.key().to_string()).collect();
            // The sink names the groups the page has (`kind`, its hidden inputs): exactly
            // those, so a group whose last card went elsewhere (another tab, an agent) gets
            // its 0, and none is sent without a target.
            if let Some(on) = on_page {
                keys = Vec::new();
                for k in on.kinds {
                    let valid = !k.is_empty()
                        && k.len() <= 32
                        && k.bytes().all(|b| b.is_ascii_lowercase() || b == b'-');
                    if valid && !keys.contains(k) {
                        keys.push(k.clone());
                    }
                }
            }
            out.kinds = keys
                .into_iter()
                .map(|k| {
                    let n = scoped(&after, &|r| r.shows == Shows::Shown && r.need.key() == k);
                    (k, n)
                })
                .collect();
            out.snoozed = Some(scoped(&after, &|r| r.shows == Shows::Snoozed));
            out.dismissed = Some(scoped(&after, &|r| r.shows == Shows::Dismissed));
        }
        CounterPage::Board => {
            // The strip shows its count only while something needs you. The sink says whether
            // the page has it (a push the page deferred for a draft may still show an old
            // count, which then gets its 0); an action's answer goes by `base`, or the card the
            // change hid or removed was in it.
            let had = match on_page {
                Some(on) => on.strip,
                None => {
                    shown(&base) > 0
                        || matches!(change, Change::Hide { .. } | Change::Remove { .. })
                }
            };
            if had {
                out.strip = Some(shown(&after));
            }
        }
        CounterPage::Home => {
            out.home_needs = Some(scoped(&after, &|r| r.shows == Shows::Shown && r.decision));
        }
        CounterPage::Activity => {
            let counted = match change {
                Change::Remove { unread, .. } => unread,
                _ => None,
            };
            out.unread = Some(counted.unwrap_or(snap.unread));
        }
        CounterPage::Other => {}
    }
    Ok(out.render()?.replace(['\r', '\n'], ""))
}

/// `GET /ui/counters`: every live counter of the page it is asked from, out of band. The
/// counters sink (`components/counters.html`) asks on each pushed pulse, when the shared
/// snapshot is current, so this reads nothing from the store.
///
/// The sink sends the counters its page has, from their hidden inputs: the Needs you page's
/// kinds (`?kind=plan&kind=…`) and the board strip's count (`strip=1`). It gets exactly those
/// back, 0 for one now gone.
pub async fn counters(
    axum::extract::State(state): axum::extract::State<AppState>,
    axum::Extension(session): axum::Extension<SessionCtx>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
    headers: HeaderMap,
) -> UiResult<Response> {
    let snap = snapshot(&state).await?;
    let pairs: Vec<(String, String)> =
        serde_urlencoded::from_str(query.as_deref().unwrap_or_default()).unwrap_or_default();
    let has_kinds = pairs.iter().any(|(k, _)| k == "kinds");
    let has_strip = pairs.iter().any(|(k, v)| k == "strip" && v == "1");
    let page_url = pairs
        .iter()
        .find_map(|(k, v)| (k == "page").then(|| v.clone()));
    let kinds: Vec<String> = pairs
        .into_iter()
        .filter_map(|(k, v)| (k == "kind").then_some(v))
        .collect();
    // `kinds=` marks a sink that sent what its page has, even nothing.
    let on_page = has_kinds.then_some(OnPage {
        kinds: &kinds,
        strip: has_strip,
    });
    let body = counters_html(
        &snap,
        &session,
        &headers,
        page_url.as_deref(),
        Change::None,
        on_page,
    )?;
    Ok((
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response())
}

/// An item action's answer with every live counter of its page (`back`, the form's page with
/// its scope, else `HX-Current-URL`), out of band, after `change` (see [`answer_item`] for
/// the rest): `extra` first (the item's other parts). The counts come from the shared snapshot (no store read); the push that follows
/// `PulseHub::invalidate` or the action's event corrects anything else that changed. With no
/// tab open there is no snapshot kept current, and only `extra` is sent rather than old
/// counts. A failure to count never fails the action that succeeded.
pub async fn answer_item_with_counters(
    state: &AppState,
    session: &SessionCtx,
    headers: &HeaderMap,
    back: &str,
    done: UiResult<Response>,
    change: Change<'_>,
    extra: String,
) -> UiResult<Response> {
    let item = is_item_request(headers);
    let body = if item && done.is_ok() {
        let hub = &state.ui.pulse;
        let latest = (hub.tx.receiver_count() > 0)
            .then(|| hub.latest.lock().ok().and_then(|l| l.clone()))
            .flatten();
        let counted =
            latest.map(|snap| counters_html(&snap, session, headers, Some(back), change, None));
        match counted {
            Some(Ok(c)) => format!("{extra}{c}"),
            Some(Err(e)) => {
                eprintln!("axl: ui counters failed: {e}");
                extra
            }
            None => extra,
        }
    } else {
        String::new()
    };
    answer_item(item, done, body)
}

/// An item action's answer. Without htmx (`item` false) the handler's own answer (a `303`
/// back to the page). With htmx: `body` (out-of-band removals of the item's other parts, or
/// nothing) with a `200` that removes the item, or the refusal as a toast.
pub fn answer_item(item: bool, done: UiResult<Response>, body: String) -> UiResult<Response> {
    if !item {
        return done;
    }
    Ok(match done {
        Ok(_) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            body,
        )
            .into_response(),
        Err(crate::ui::views::UiError::Internal(e)) => {
            eprintln!("axl: ui error: {e}");
            item_refused("Something went wrong.")
        }
        Err(crate::ui::views::UiError::NotFound(what)) => item_refused(what),
        Err(e) => item_refused(&e.to_string()),
    })
}
