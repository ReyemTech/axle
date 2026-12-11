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
//!   rendered fragments to each `/ui/live` stream as the `pulse` and `needs-strip` events.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use askama::Template;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tokio::sync::{Notify, watch};
use tokio::time::{Duration, Instant};

use crate::events::Event;
use crate::http::AppState;
use crate::ui::needs::{Needs, NeedsFragment};
use crate::ui::views::{Frames, Labels, PulseFragment, UiResult, pulse_with};

/// At most one pulse computation per this long, however many events arrive.
pub const PULSE_MIN_GAP: Duration = Duration::from_secs(1);
/// With tabs open and no event, the pulse is still recomputed this often (the live count
/// follows heartbeats, which publish no event).
pub const PULSE_SAFETY: Duration = Duration::from_secs(30);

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

/// One computation of the top bar's counts (and the Needs you strip's summary) per burst
/// of events, shared by every `/ui/live` stream. Started by the first stream.
pub struct PulseHub {
    tx: watch::Sender<Option<Push>>,
    kick: Notify,
    /// The last push is older than the last event (or there was none yet).
    stale: AtomicBool,
    started: AtomicBool,
}

impl Default for PulseHub {
    fn default() -> Self {
        let (tx, _) = watch::channel(None);
        Self {
            tx,
            kick: Notify::new(),
            stale: AtomicBool::new(true),
            started: AtomicBool::new(false),
        }
    }
}

impl PulseHub {
    /// A stream's subscription and the latest push to send it first (a reconnecting tab
    /// catches up without waiting for the next event).
    pub fn subscribe(&self, state: &AppState) -> (watch::Receiver<Option<Push>>, Option<Push>) {
        if !self.started.swap(true, Ordering::SeqCst) {
            tokio::spawn(run(state.clone()));
        }
        let rx = self.tx.subscribe();
        let current = rx.borrow().clone();
        if self.stale.load(Ordering::SeqCst) {
            self.kick.notify_one();
        }
        (rx, current)
    }
}

/// Events that cannot change a count.
fn relevant(event: &Event) -> bool {
    !matches!(
        event,
        Event::WakeRequested { .. }
            | Event::AutonomyWakeRequested { .. }
            | Event::WakeCancelled { .. }
            | Event::WakeResult { .. }
            | Event::ResetRequested { .. }
            | Event::EnrollmentChanged { .. }
    )
}

async fn run(state: AppState) {
    let hub = &state.ui.pulse;
    let mut rx = state.bus.subscribe();
    let shutdown = state.shutdown.clone();
    let mut last: Option<Instant> = None;
    loop {
        let trigger = tokio::select! {
            received = rx.recv() => match received {
                Ok(event) => relevant(&event),
                Err(RecvError::Lagged(_)) => true,
                Err(RecvError::Closed) => return,
            },
            () = hub.kick.notified() => true,
            () = tokio::time::sleep(PULSE_SAFETY) => true,
            () = shutdown.wait() => return,
        };
        if !trigger {
            continue;
        }
        hub.stale.store(true, Ordering::SeqCst);
        // The first event after a quiet second is computed at once (an action's counts follow
        // it immediately); a burst waits out the gap and is computed once.
        if let Some(t) = last {
            tokio::select! {
                () = tokio::time::sleep_until(t + PULSE_MIN_GAP) => {}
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
        if hub.tx.receiver_count() == 0 {
            // Nobody is watching: the next stream to open asks for a fresh one.
            continue;
        }
        last = Some(Instant::now());
        match compute(&state).await {
            Ok(frames) => {
                hub.stale.store(false, Ordering::SeqCst);
                hub.tx.send_replace(Some(Arc::new(frames)));
            }
            Err(e) => eprintln!("axl: ui pulse failed: {e}"),
        }
    }
}

/// The `pulse` (top bar counts with the Needs you tab's count out of band) and
/// `needs-strip` (the strip's summary, rows loaded on open) frames.
pub async fn compute(state: &AppState) -> UiResult<Frames> {
    let mut labels = Labels::load(&*state.store).await?;
    let needs = Needs::load(state, &mut labels).await?;
    let p = pulse_with(state, &mut labels, needs.len()).await?;
    let one_line = |s: String| s.replace(['\r', '\n'], " ");
    let pulse = one_line(PulseFragment { p, oob: true }.render()?);
    let strip = one_line(NeedsFragment::summary(needs).render()?);
    Ok(vec![("pulse".into(), pulse), ("needs-strip".into(), strip)])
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
