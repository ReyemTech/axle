//! `GET /v1/operator/events` (`docs/operator-api.md`, "Events"): the scope's public events
//! (`axle.event/1`, ids and states only) as server-sent events, each with `id:` = its outbox
//! sequence (for a row that committed late on Postgres, the highest one sent before it).
//!
//! Every event is read from the outbox, never taken from the broadcast: the bus only wakes
//! the stream, which then reads the rows after its cursor. So a replay and the live part are
//! the same read, in `seq` order, with nothing sent twice and nothing skipped between them;
//! and on Postgres the relay wakes it for every replica's rows too. Subscribing comes before
//! the stream's start position is read, so nothing committed in between is missed.
//!
//! With `Last-Event-ID: N` the stream starts after N when the outbox still holds N;
//! otherwise (pruned, or never one of this scope's ids) it sends one `reset` event, whose
//! `id:` is the newest row, and starts there. On Postgres a row that commits after a
//! higher one the client already had, while it was away, is not replayed: the resume is
//! exactly-once, and catching it would resend the rows before `Last-Event-ID`. Every `operator_stream_recheck` (30 s) it verifies its token
//! again and ends when the token is revoked or lost the scope's grant (through `/ui/api`:
//! when the UI session is gone, as after logout).

use std::collections::{HashMap, HashSet, VecDeque};
use std::convert::Infallible;

use axum::Extension;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use futures_util::Stream;
use tokio::sync::broadcast::error::RecvError;

use crate::domain::ProjectId;
use crate::events::Event;
use crate::events_public::{event_id, project_of, public_json};
use crate::http::scope::{GrantedScope, RequestScope};
use crate::http::{ApiError, AppState};

/// Rows read per outbox page.
const PAGE: u32 = 500;
/// How far behind its cursor each read looks again: Postgres can commit a lower `seq` after
/// a higher one (concurrent writers), as `events::RELAY_LOOKBACK` says.
const LOOKBACK: i64 = 256;
/// The event a stream sends instead of a replay it cannot give: re-read everything.
pub const RESET: &str = "reset";

pub(super) async fn events(
    State(state): State<AppState>,
    Extension(RequestScope(scope)): Extension<RequestScope>,
    ui: Option<Extension<super::UiSession>>,
    headers: HeaderMap,
) -> Result<Sse<impl Stream<Item = Result<SseEvent, Infallible>> + use<>>, ApiError> {
    // Through `/ui/api` the UI session is rechecked; otherwise `require_token` let the
    // request through, so the header is there, kept to verify it again.
    let presented = match ui {
        Some(Extension(session)) => Credential::Session(session.0),
        None => Credential::Token(
            headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(crate::http::bearer)
                .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized"))?
                .to_string(),
        ),
    };
    let last = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty());
    state.bus.wait_relay_ready().await;
    // Before the start position is read: a row committed after it wakes this stream.
    let rx = state.bus.subscribe();
    // From now: the newest row, and the rows already visible within [`LOOKBACK`] of it, so
    // a lower `seq` that commits late is still sent (as the relay starts).
    let newest = || async {
        let start = state
            .store
            .outbox_start_cursor(LOOKBACK)
            .await
            .map_err(ApiError::internal)?;
        let high = start.high_watermark;
        Ok::<_, ApiError>((high - LOOKBACK, high, start.recent.into_iter().collect()))
    };
    let ((floor, cursor, seen), reset) = match last {
        None => (newest().await?, false),
        Some(raw) => match raw.parse::<i64>() {
            Ok(n) if n > 0 && kept(&state, n).await? => ((n, n, HashSet::new()), false),
            _ => (newest().await?, true),
        },
    };
    let mut pending = VecDeque::new();
    if reset {
        // The newest row's id (none on an empty outbox, which clears it), so a client that
        // reconnects before the next event resumes from here instead of resetting again.
        let id = if cursor > 0 {
            cursor.to_string()
        } else {
            String::new()
        };
        pending.push_back(SseEvent::default().event(RESET).id(id).data("{}"));
    }
    let tail = Tail {
        state: state.clone(),
        scope,
        presented,
        rx,
        every: state.config.operator_stream_recheck,
        checked: tokio::time::Instant::now(),
        floor,
        cursor,
        seen,
        keys: HashMap::new(),
        pending,
        // The replay: everything after the start position, before waiting.
        read: true,
    };
    let stream = futures_util::stream::unfold(tail, |mut t| async move {
        let event = t.next().await?;
        Some((Ok(event), t))
    });
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

/// Whether the outbox still holds row `n` of this scope.
async fn kept(state: &AppState, n: i64) -> Result<bool, ApiError> {
    let rows = state
        .store
        .relay_outbox_since(n - 1, 1)
        .await
        .map_err(ApiError::internal)?;
    Ok(rows.first().is_some_and(|r| r.seq == n))
}

/// What a stream verifies again every recheck.
enum Credential {
    /// The operator token it was opened with.
    Token(String),
    /// The UI session (cookie value) it was opened under, through `/ui/api`.
    Session(String),
}

/// One stream's position and what it has yet to send.
struct Tail {
    state: AppState,
    scope: GrantedScope,
    presented: Credential,
    rx: tokio::sync::broadcast::Receiver<Event>,
    /// How often the token is verified again, and when it last was.
    every: std::time::Duration,
    checked: tokio::time::Instant,
    /// Nothing at or before it is sent: `Last-Event-ID`, or [`LOOKBACK`] before the
    /// newest row (the rows in between that were already visible are in `seen`).
    floor: i64,
    /// The highest `seq` read.
    cursor: i64,
    /// The `seq`s read within [`LOOKBACK`] of the cursor, so a reread sends none twice.
    seen: HashSet<i64>,
    /// Project keys by id (`None`: gone), for one page: an adoption renames a key in place.
    keys: HashMap<ProjectId, Option<String>>,
    pending: VecDeque<SseEvent>,
    /// The outbox may have rows after the cursor.
    read: bool,
}

impl Tail {
    /// The next event to send; `None` ends the stream (shutdown, a revoked token, a store
    /// error: the client reconnects with its last id).
    async fn next(&mut self) -> Option<SseEvent> {
        loop {
            // Due before any event, so a replay or a slow reader never outlasts a revoke.
            let due = self.checked + self.every;
            if tokio::time::Instant::now() >= due {
                if !self.still_live().await {
                    return None;
                }
                self.checked = tokio::time::Instant::now();
                // Also a safety net for a wake-up that never came.
                self.read = true;
                continue;
            }
            if let Some(event) = self.pending.pop_front() {
                return Some(event);
            }
            if self.read {
                self.read = false;
                match self.read_outbox().await {
                    // A full page: read on once it is sent.
                    Ok(more) => self.read = more,
                    Err(e) => {
                        eprintln!("axl: operator event stream: {e}");
                        return None;
                    }
                }
                continue;
            }
            tokio::select! {
                received = self.rx.recv() => match received {
                    Ok(_) | Err(RecvError::Lagged(_)) => self.read = true,
                    Err(RecvError::Closed) => return None,
                },
                () = tokio::time::sleep_until(due) => {}
                () = self.state.shutdown.wait() => return None,
            }
        }
    }

    /// Whether the token is still live and still granted this scope, or the UI session
    /// still signed in.
    async fn still_live(&self) -> bool {
        let presented = match &self.presented {
            Credential::Token(t) => t,
            Credential::Session(id) => return crate::ui::still_live(&self.state, id).await,
        };
        match self
            .state
            .auth
            .verify_scoped(presented, self.state.clock.now())
            .await
        {
            Ok(Some(v)) => v.scopes.iter().any(|s| s.id.to_string() == self.scope.id),
            Ok(None) => false,
            Err(e) => {
                eprintln!("axl: operator event stream recheck: {e}");
                false
            }
        }
    }

    /// Queues one page of public rows after the cursor (and late rows within [`LOOKBACK`]
    /// of it); `true` when more may follow. One page at a time keeps the queue bounded.
    async fn read_outbox(&mut self) -> crate::store::StoreResult<bool> {
        {
            self.keys.clear();
            let after = self.floor.max(self.cursor - LOOKBACK);
            let rows = self.state.store.relay_outbox_since(after, PAGE).await?;
            let full = rows.len() >= PAGE as usize;
            let mut fresh = false;
            for row in rows {
                self.cursor = self.cursor.max(row.seq);
                if !self.seen.insert(row.seq) {
                    continue;
                }
                fresh = true;
                let Ok(event) = Event::from_outbox(&row.kind, row.payload) else {
                    continue;
                };
                let Some(project) = project_of(&event) else {
                    continue;
                };
                let Some(key) = self.key(project).await? else {
                    continue;
                };
                let id = event_id(&self.scope.id, row.seq);
                if let Some(body) = public_json(&event, project, &key, &id, row.created_at) {
                    // The highest `seq` read, never lower: a late row's own would move a
                    // client's `Last-Event-ID` back and replay what it had.
                    self.pending.push_back(
                        SseEvent::default()
                            .id(self.cursor.to_string())
                            .data(body.to_string()),
                    );
                }
            }
            let low = self.cursor - LOOKBACK;
            self.seen.retain(|seq| *seq >= low);
            // A full page of rows already seen is the lookback, not a backlog.
            Ok(full && fresh)
        }
    }

    async fn key(&mut self, project: ProjectId) -> crate::store::StoreResult<Option<String>> {
        if let Some(key) = self.keys.get(&project) {
            return Ok(key.clone());
        }
        let key = self.state.store.get_project(project).await?.map(|p| p.key);
        self.keys.insert(project, key.clone());
        Ok(key)
    }
}
