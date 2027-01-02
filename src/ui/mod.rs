//! The web UI (spec §12, §7): sign-in per `AXL_UI_AUTH` (none, admin secret or trusted
//! header) with a server-side cookie session, CSRF on
//! every POST, Home, the board, task pages, Activity (messages and finished tasks), projects and tokens,
//! the human's actions, and a live SSE stream that re-renders changed cards.
//!
//! UI routes do not use bearer tokens. A request is signed in by the `axl_ui_<suffix>` cookie
//! (a session stored in the database, `ui_sessions`, keyed by the SHA-256 of the cookie value,
//! so every replica knows it; the suffix is per server, see [`cookie_name`]) or, in
//! trusted-header mode, by the header an auth proxy sets, or, with no sign-in, by an anonymous session started on first visit (which
//! only serves allowlisted `Host` headers, against DNS rebinding). Every non-GET request must carry the session's CSRF token, as the form
//! field `csrf` or the `X-CSRF-Token` header (what htmx requests send). A non-GET request
//! whose session this server does not know (another server on the same host overwrote the
//! cookie, or this one restarted) is not performed: it is sent back to retry with a fresh
//! session (see [`session_refreshed`]).

pub mod actions;
pub mod activity;
pub mod admin;
pub mod admin_health;
pub mod agent_context;
pub mod assets;
pub mod auto_merge;
mod backlog;
pub mod capabilities;
pub mod chat;
mod checks;
pub mod components;
pub mod config_repo;
pub mod connect;
pub mod delivery;
pub mod effects;
mod engine;
pub mod fleet;
pub mod github_app;
pub mod github_credentials;
pub mod handoff;
pub mod home;
mod knowledge;
pub use crate::service::markdown;
pub mod move_grant;
pub mod nav;
pub mod needs;
pub mod offers;
pub mod options;
pub mod owner_merge;
pub use crate::service::plan_auto_chip as plan_auto;
mod process_metrics;
pub mod projects;
mod queue;
pub mod react;
pub mod reason;
pub mod registry;
pub mod settings;
pub mod signals;
mod standing_jobs;
pub mod task_page;
pub mod task_sources;
pub mod timeline;
pub mod transport;
pub mod usage;
pub mod views;

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::{Form, Query, Request, State};
use axum::http::{Extensions, HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Extension, Router};
use futures_util::{Stream, StreamExt};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use tokio::sync::broadcast::error::RecvError;

use crate::config::UiAuth;
use crate::http::AppState;
use crate::http::enroll::client_ip;
use crate::http::rate_limit::SharedLimiter;
use crate::store::{StoreResult, UiSessionRow, ui_session_key};

/// The session cookie's name prefix; each server appends its own suffix ([`cookie_name`]).
pub const COOKIE_PREFIX: &str = "axl_ui";
/// Shown after a form was sent back because its session was unknown.
pub const SESSION_REFRESHED: &str = "Your session was refreshed, please try again.";
/// How long a UI session lasts after login.
pub const SESSION_TTL: Duration = Duration::hours(12);
/// Login attempts allowed per client IP per minute.
pub const LOGIN_PER_MINUTE: u32 = 10;
/// How stale a session's `last_seen` may get before a request writes it again.
const LAST_SEEN_EVERY: Duration = Duration::minutes(5);
/// The longest `identity` a session stores (a trusted header's value is cut to this).
const IDENTITY_MAX: usize = 256;
/// How often an idle live stream re-checks that its session is still signed in.
const LIVE_SESSION_RECHECK: std::time::Duration = std::time::Duration::from_secs(30);
/// Largest form body a UI POST may send.
const FORM_LIMIT: usize = 256 * 1024;
/// Maximum number of rendered Board fragments retained by one server.
const BOARD_FRAGMENT_CACHE_CAP: usize = 128;
/// Leave one render slot for misses serialized through the overflow gate.
const MAX_ACTIVE_BOARD_RENDERS: usize = BOARD_FRAGMENT_CACHE_CAP - 1;

/// The rendered Board fragment's inputs, excluding the viewer-specific CSRF token.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct BoardFragmentKey {
    pub generation: u64,
    /// Lease countdowns and auto-ack windows need to advance during periodic refreshes.
    pub time_bucket: i64,
    pub project: Option<String>,
    pub priority: Option<String>,
    pub expanded_all: bool,
    pub expanded: String,
    pub compact: bool,
    /// Preserve links for an explicitly selected All projects scope.
    pub all_projects: bool,
}

/// Bounded in-memory cache for shared Board markup. Per-key async gates coalesce misses;
/// cached strings contain a CSRF placeholder that the request replaces before responding.
pub(super) struct BoardFragmentCache {
    entries: tokio::sync::Mutex<HashMap<BoardFragmentKey, String>>,
    flight_registry: std::sync::Mutex<BoardFlightRegistry>,
    /// Serializes misses that cannot register a per-key flight because the map is full.
    overflow_render: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct BoardFlightRegistry {
    flights: HashMap<BoardFragmentKey, std::sync::Arc<BoardRenderFlight>>,
    overflow_users: usize,
}

struct BoardRenderFlight {
    gate: tokio::sync::Mutex<()>,
    users: std::sync::atomic::AtomicUsize,
}

enum BoardRenderPermit<'a> {
    Keyed(BoardRenderFlightGuard<'a>),
    Overflow { _guard: BoardOverflowGuard<'a> },
}

struct BoardRenderFlightGuard<'a> {
    cache: &'a BoardFragmentCache,
    key: BoardFragmentKey,
    flight: std::sync::Arc<BoardRenderFlight>,
}

struct BoardOverflowGuard<'a> {
    cache: &'a BoardFragmentCache,
}

impl Drop for BoardOverflowGuard<'_> {
    fn drop(&mut self) {
        let mut registry = self
            .cache
            .flight_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        registry.overflow_users -= 1;
    }
}

impl Drop for BoardRenderFlightGuard<'_> {
    fn drop(&mut self) {
        let mut registry = self
            .cache
            .flight_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = self
            .flight
            .users
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        if previous == 1
            && registry
                .flights
                .get(&self.key)
                .is_some_and(|active| std::sync::Arc::ptr_eq(active, &self.flight))
        {
            registry.flights.remove(&self.key);
        }
    }
}

impl Default for BoardFragmentCache {
    fn default() -> Self {
        Self {
            entries: tokio::sync::Mutex::new(HashMap::new()),
            flight_registry: std::sync::Mutex::new(BoardFlightRegistry::default()),
            overflow_render: tokio::sync::Mutex::new(()),
        }
    }
}

impl BoardFragmentCache {
    pub async fn get_or_render<E, F, Fut>(
        &self,
        key: BoardFragmentKey,
        render: F,
    ) -> Result<String, E>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<String, E>>,
    {
        if let Some(hit) = self.entries.lock().await.get(&key).cloned() {
            return Ok(hit);
        }

        // Each key has its own gate, so identical misses share work without serializing
        // unrelated renders. The active-user count keeps a gate registered until all queued
        // callers have released it, including when a render fails or a future is cancelled.
        let _permit = self.join_flight(&key);
        let _gate = match &_permit {
            BoardRenderPermit::Keyed(flight) => flight.flight.gate.lock().await,
            BoardRenderPermit::Overflow { .. } => self.overflow_render.lock().await,
        };
        if let Some(hit) = self.entries.lock().await.get(&key).cloned() {
            return Ok(hit);
        }
        let rendered = render().await?;
        let mut entries = self.entries.lock().await;
        entries.retain(|cached, _| {
            cached.generation == key.generation && cached.time_bucket == key.time_bucket
        });
        if entries.len() >= BOARD_FRAGMENT_CACHE_CAP
            && let Some(oldest) = entries.keys().next().cloned()
        {
            entries.remove(&oldest);
        }
        entries.insert(key.clone(), rendered.clone());
        Ok(rendered)
    }

    fn join_flight(&self, key: &BoardFragmentKey) -> BoardRenderPermit<'_> {
        let mut registry = self
            .flight_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(flight) = registry.flights.get(key).cloned() {
            flight
                .users
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return BoardRenderPermit::Keyed(BoardRenderFlightGuard {
                cache: self,
                key: key.clone(),
                flight,
            });
        }
        // Once overflow is queued, do not admit new keyed flights. Otherwise a slot released
        // while an overflow render holds its gate could let the same key bypass that gate.
        if registry.overflow_users > 0 {
            registry.overflow_users += 1;
            return BoardRenderPermit::Overflow {
                _guard: BoardOverflowGuard { cache: self },
            };
        }
        if registry.flights.len() >= MAX_ACTIVE_BOARD_RENDERS {
            registry.overflow_users += 1;
            return BoardRenderPermit::Overflow {
                _guard: BoardOverflowGuard { cache: self },
            };
        }
        let flight = std::sync::Arc::new(BoardRenderFlight {
            gate: tokio::sync::Mutex::new(()),
            users: std::sync::atomic::AtomicUsize::new(0),
        });
        registry.flights.insert(key.clone(), flight.clone());
        flight
            .users
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        BoardRenderPermit::Keyed(BoardRenderFlightGuard {
            cache: self,
            key: key.clone(),
            flight,
        })
    }
}

#[cfg(test)]
mod board_fragment_cache_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn key(generation: u64, project: Option<&str>) -> BoardFragmentKey {
        BoardFragmentKey {
            generation,
            time_bucket: 0,
            project: project.map(str::to_owned),
            priority: None,
            expanded_all: false,
            expanded: String::new(),
            compact: false,
            all_projects: false,
        }
    }

    #[tokio::test]
    async fn same_key_concurrent_misses_render_once() {
        let cache = std::sync::Arc::new(BoardFragmentCache::default());
        let renders = std::sync::Arc::new(AtomicUsize::new(0));
        let mut requests = Vec::new();
        for _ in 0..8 {
            let cache = cache.clone();
            let renders = renders.clone();
            requests.push(tokio::spawn(async move {
                cache
                    .get_or_render(key(1, None), || async move {
                        renders.fetch_add(1, Ordering::SeqCst);
                        tokio::task::yield_now().await;
                        Ok::<_, ()>("columns".to_string())
                    })
                    .await
                    .unwrap()
            }));
        }
        for request in requests {
            assert_eq!(request.await.unwrap(), "columns");
        }
        assert_eq!(renders.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn different_keys_render_concurrently() {
        let cache = std::sync::Arc::new(BoardFragmentCache::default());
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let mut requests = Vec::new();
        for project in ["one", "two"] {
            let cache = cache.clone();
            let barrier = barrier.clone();
            requests.push(tokio::spawn(async move {
                cache
                    .get_or_render(key(1, Some(project)), || async move {
                        barrier.wait().await;
                        Ok::<_, ()>(project.to_string())
                    })
                    .await
                    .unwrap()
            }));
        }
        for request in requests {
            request.await.unwrap();
        }
    }

    #[tokio::test]
    async fn failed_miss_is_retried_by_waiting_caller() {
        let cache = std::sync::Arc::new(BoardFragmentCache::default());
        let started = std::sync::Arc::new(tokio::sync::Notify::new());
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let renders = std::sync::Arc::new(AtomicUsize::new(0));
        let first = {
            let cache = cache.clone();
            let started = started.clone();
            let release = release.clone();
            tokio::spawn(async move {
                cache
                    .get_or_render(key(1, None), || async move {
                        started.notify_one();
                        release.notified().await;
                        Err::<String, _>("first render failed")
                    })
                    .await
            })
        };
        started.notified().await;
        let retry = {
            let cache = cache.clone();
            let renders = renders.clone();
            tokio::spawn(async move {
                cache
                    .get_or_render(key(1, None), || async move {
                        renders.fetch_add(1, Ordering::SeqCst);
                        Ok::<_, &str>("recovered".to_string())
                    })
                    .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        release.notify_one();
        assert_eq!(first.await.unwrap(), Err("first render failed"));
        assert_eq!(retry.await.unwrap().unwrap(), "recovered");
        assert_eq!(renders.load(Ordering::SeqCst), 1);
        assert!(cache.flight_registry.lock().unwrap().flights.is_empty());
    }

    #[tokio::test]
    async fn active_flight_map_is_bounded() {
        let cache = BoardFragmentCache::default();
        let mut active = Vec::new();
        for index in 0..MAX_ACTIVE_BOARD_RENDERS {
            active.push(cache.join_flight(&key(1, Some(&index.to_string()))));
        }
        assert!(matches!(
            cache.join_flight(&key(1, Some("overflow"))),
            BoardRenderPermit::Overflow { .. }
        ));
        drop(active);
        let registry = cache.flight_registry.lock().unwrap();
        assert!(registry.flights.is_empty());
        assert_eq!(registry.overflow_users, 0);
    }

    #[tokio::test]
    async fn concurrent_overflow_misses_render_once() {
        let cache = std::sync::Arc::new(BoardFragmentCache::default());
        let mut active = Vec::new();
        for index in 0..MAX_ACTIVE_BOARD_RENDERS {
            active.push(cache.join_flight(&key(1, Some(&index.to_string()))));
        }

        let renders = std::sync::Arc::new(AtomicUsize::new(0));
        let start = std::sync::Arc::new(tokio::sync::Barrier::new(8));
        let mut requests = Vec::new();
        for _ in 0..8 {
            let cache = cache.clone();
            let renders = renders.clone();
            let start = start.clone();
            requests.push(tokio::spawn(async move {
                start.wait().await;
                cache
                    .get_or_render(key(1, Some("overflow")), || async move {
                        renders.fetch_add(1, Ordering::SeqCst);
                        tokio::task::yield_now().await;
                        Ok::<_, ()>("columns".to_string())
                    })
                    .await
                    .unwrap()
            }));
        }
        for request in requests {
            assert_eq!(request.await.unwrap(), "columns");
        }
        assert_eq!(renders.load(Ordering::SeqCst), 1);
        assert_eq!(
            cache.flight_registry.lock().unwrap().flights.len(),
            MAX_ACTIVE_BOARD_RENDERS
        );
        drop(active);
        assert!(cache.flight_registry.lock().unwrap().flights.is_empty());
    }

    #[tokio::test]
    async fn overflow_render_prevents_new_keyed_flights_until_waiters_finish() {
        let cache = std::sync::Arc::new(BoardFragmentCache::default());
        let mut active = Vec::new();
        for index in 0..MAX_ACTIVE_BOARD_RENDERS {
            active.push(cache.join_flight(&key(1, Some(&index.to_string()))));
        }

        let renders = std::sync::Arc::new(AtomicUsize::new(0));
        let started = std::sync::Arc::new(tokio::sync::Notify::new());
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let first = {
            let cache = cache.clone();
            let renders = renders.clone();
            let started = started.clone();
            let release = release.clone();
            tokio::spawn(async move {
                cache
                    .get_or_render(key(1, Some("overflow")), || async move {
                        renders.fetch_add(1, Ordering::SeqCst);
                        started.notify_one();
                        release.notified().await;
                        Ok::<_, ()>("columns".to_string())
                    })
                    .await
                    .unwrap()
            })
        };
        started.notified().await;

        // A keyed flight finishes while the overflow render owns the shared gate.
        drop(active.pop().unwrap());
        let second = {
            let cache = cache.clone();
            let renders = renders.clone();
            tokio::spawn(async move {
                cache
                    .get_or_render(key(1, Some("overflow")), || async move {
                        renders.fetch_add(1, Ordering::SeqCst);
                        Ok::<_, ()>("wrong second render".to_string())
                    })
                    .await
                    .unwrap()
            })
        };
        for _ in 0..100 {
            if cache.flight_registry.lock().unwrap().overflow_users == 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(cache.flight_registry.lock().unwrap().overflow_users, 2);
        assert!(matches!(
            cache.join_flight(&key(1, Some("another-key"))),
            BoardRenderPermit::Overflow { .. }
        ));
        release.notify_one();

        assert_eq!(first.await.unwrap(), "columns");
        assert_eq!(second.await.unwrap(), "columns");
        assert_eq!(renders.load(Ordering::SeqCst), 1);
        drop(active);
        let registry = cache.flight_registry.lock().unwrap();
        assert!(registry.flights.is_empty());
        assert_eq!(registry.overflow_users, 0);
    }

    #[test]
    fn every_view_input_is_part_of_the_key() {
        let base = key(1, None);
        let mut variants = Vec::new();
        let mut value = base.clone();
        value.priority = Some("high".into());
        variants.push(value);
        let mut value = base.clone();
        value.expanded_all = true;
        variants.push(value);
        let mut value = base.clone();
        value.expanded = "open".into();
        variants.push(value);
        let mut value = base.clone();
        value.compact = true;
        variants.push(value);
        let mut value = base.clone();
        value.all_projects = true;
        variants.push(value);
        let mut value = base.clone();
        value.project = Some("project".into());
        variants.push(value);
        let mut value = base.clone();
        value.generation += 1;
        variants.push(value);
        let mut value = base.clone();
        value.time_bucket += 1;
        variants.push(value);
        assert!(variants.into_iter().all(|variant| variant != base));

        let all_open = BoardFragmentKey {
            expanded_all: true,
            expanded: "open".into(),
            ..base.clone()
        };
        let all_delivering = BoardFragmentKey {
            expanded_all: true,
            expanded: "delivering".into(),
            ..base
        };
        assert_ne!(all_open, all_delivering);
    }

    #[tokio::test]
    async fn generation_and_project_are_distinct_keys_and_storage_is_bounded() {
        let cache = BoardFragmentCache::default();
        for (generation, project) in [(1, None), (2, None), (2, Some("project"))] {
            cache
                .get_or_render(key(generation, project), || async {
                    Ok::<_, ()>("columns".to_string())
                })
                .await
                .unwrap();
        }
        assert_eq!(
            cache.entries.lock().await.len(),
            2,
            "old generations pruned"
        );

        cache
            .get_or_render(
                BoardFragmentKey {
                    time_bucket: 1,
                    ..key(2, None)
                },
                || async { Ok::<_, ()>("columns".to_string()) },
            )
            .await
            .unwrap();
        assert_eq!(
            cache.entries.lock().await.len(),
            1,
            "old time buckets pruned"
        );

        for index in 0..BOARD_FRAGMENT_CACHE_CAP + 8 {
            cache
                .get_or_render(key(3, Some(&index.to_string())), || async {
                    Ok::<_, ()>("columns".to_string())
                })
                .await
                .unwrap();
        }
        assert!(cache.entries.lock().await.len() <= BOARD_FRAGMENT_CACHE_CAP);
    }
}

/// The UI's cookie names, the login rate limit and the top bar's shared counts. Sessions
/// themselves live in the database (`Store::ui_session`), so every replica knows them.
pub struct UiState {
    /// Login attempts per client IP, shared by every replica.
    login_limit: SharedLimiter,
    /// Set once this server has deleted the stored sessions its sign-in rules do not accept
    /// ([`sweep_foreign_sessions`]).
    swept: tokio::sync::OnceCell<()>,
    /// This server's session cookie name.
    cookie: String,
    /// The one-shot cookie that shows `SESSION_REFRESHED` on the next page.
    notice_cookie: String,
    /// The one-shot cookie a successful owner write sets: the next full page recomputes the
    /// shared top-bar counts (a write may publish no event).
    wrote_cookie: String,
    /// The remembered project scope's cookie (`nav`).
    pub(crate) scope_cookie: String,
    /// The top bar's counts, computed once per burst of events for every open tab.
    pub pulse: transport::PulseHub,
    /// Server-wide Board fragment cache, shared across tabs and sessions.
    pub(super) board_fragments: BoardFragmentCache,
}

/// The signed-in request's session, for handlers (the CSRF token goes into every page).
#[derive(Debug, Clone)]
pub struct SessionCtx {
    pub id: String,
    pub csrf: String,
    /// Whether the page offers "Log out" (not when the UI has no sign-in).
    pub logout: bool,
    /// A one-line notice for the top of the page (after a session refresh).
    pub notice: Option<&'static str>,
    /// A boosted navigation: the page renders only its content (`transport`).
    pub partial: bool,
    /// The remembered project scope (the top bar's picker, `nav::SCOPE_COOKIE`); `None` is
    /// All projects. Pages read it through [`nav::scoped_project`].
    pub scope: Option<crate::domain::ProjectId>,
}

/// The session cookie name for a server bound to `bind` and reached at `public_url`:
/// `axl_ui_` plus 8 hex digits of a hash of both. Browsers key cookies by host, not port, so
/// two servers on one host (say :7420 and :7421) need different names or each overwrites the
/// other's session. The name is stable across restarts of the same server.
pub fn cookie_name(bind: SocketAddr, public_url: Option<&str>) -> String {
    let digest = Sha256::digest(format!("{bind}|{}", public_url.unwrap_or("")).as_bytes());
    let suffix: String = digest[..4].iter().map(|b| format!("{b:02x}")).collect();
    format!("{COOKIE_PREFIX}_{suffix}")
}

impl UiState {
    /// Sessions under the cookie `cookie` (see [`cookie_name`]).
    pub fn new(cookie: String) -> Self {
        Self {
            login_limit: SharedLimiter::per_minute("ui_login", LOGIN_PER_MINUTE),
            swept: tokio::sync::OnceCell::new(),
            notice_cookie: format!("{cookie}_notice"),
            wrote_cookie: format!("{cookie}_wrote"),
            scope_cookie: format!("{cookie}_scope"),
            cookie,
            pulse: transport::PulseHub::default(),
            board_fragments: BoardFragmentCache::default(),
        }
    }

    /// This server's session cookie name.
    pub fn cookie(&self) -> &str {
        &self.cookie
    }
}

/// Starts a session for `identity` expiring `SESSION_TTL` after `now` (the store drops the
/// expired ones first). The cookie value is fresh randomness, never one the client chose, and
/// only its hash is stored.
async fn create_session(
    state: &AppState,
    identity: &str,
    now: OffsetDateTime,
) -> StoreResult<SessionCtx> {
    let ctx = SessionCtx {
        id: random_hex(),
        csrf: random_hex(),
        logout: true,
        notice: None,
        partial: false,
        scope: None,
    };
    sweep_foreign_sessions(state).await;
    let identity: String = identity.chars().take(IDENTITY_MAX).collect();
    let key = ui_session_key(&ctx.id);
    state
        .store
        .create_ui_session(&UiSessionRow {
            realm: session_realm(state, &key).await,
            id: key,
            identity,
            csrf: ctx.csrf.clone(),
            created_at: now,
            last_seen: now,
            expires_at: now + SESSION_TTL,
        })
        .await?;
    Ok(ctx)
}

/// PBKDF2-HMAC-SHA256 rounds that turn the admin secret into the key [`session_realm`] signs
/// with when the server has no `AXL_SECRET_KEY`: what an offline guess at the secret costs
/// for someone holding a copy of the database. Debug builds (tests, `cargo run`) use far
/// fewer, so a test never waits seconds for it; a release binary, the only kind deployed,
/// uses the full count. (A debug and a release server on one database therefore disagree on
/// realms and sign each other's sessions out.)
#[cfg(not(debug_assertions))]
const REALM_KEY_ROUNDS: u32 = 600_000;
#[cfg(debug_assertions)]
const REALM_KEY_ROUNDS: u32 = 1_000;

/// The PBKDF2 realm keys by admin secret, each derived once per process.
fn pbkdf2_cell(secret: &str) -> std::sync::Arc<tokio::sync::OnceCell<[u8; 32]>> {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};
    type Cells = Mutex<HashMap<String, Arc<tokio::sync::OnceCell<[u8; 32]>>>>;
    static CELLS: OnceLock<Cells> = OnceLock::new();
    CELLS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(secret.to_string())
        .or_default()
        .clone()
}

/// PBKDF2-HMAC-SHA256 of `secret` (`REALM_KEY_ROUNDS`, a fixed salt, so every server on one
/// database derives the same key), computed once per process on a blocking thread; callers
/// await the one computation.
async fn pbkdf2_realm_key(secret: &str) -> [u8; 32] {
    let cell = pbkdf2_cell(secret);
    let secret = secret.to_string();
    *cell
        .get_or_init(|| async move {
            tokio::task::spawn_blocking(move || {
                let mut key = [0u8; 32];
                ring::pbkdf2::derive(
                    ring::pbkdf2::PBKDF2_HMAC_SHA256,
                    std::num::NonZeroU32::new(REALM_KEY_ROUNDS).expect("non-zero"),
                    b"axl-ui-realm-key-v1",
                    secret.as_bytes(),
                    &mut key,
                );
                key
            })
            .await
            .expect("the PBKDF2 derivation does not panic")
        })
        .await
}

/// Starts deriving the realm key in the background when this server will need the slow
/// path (an admin secret, no `AXL_SECRET_KEY`), so no request waits for it. Called when the
/// server's state is built; a no-op outside a Tokio runtime (the first request derives it).
pub(crate) fn prepare_realm_key(config: &crate::config::ServerConfig) {
    if config.secret_key.is_some() {
        return;
    }
    let (Some(secret), Ok(rt)) = (
        config.ui_auth.secret(),
        tokio::runtime::Handle::try_current(),
    ) else {
        return;
    };
    let secret = secret.to_string();
    rt.spawn(async move {
        pbkdf2_realm_key(&secret).await;
    });
}

/// The key [`session_realm`] signs with. Without an admin secret, empty. With one:
/// HMAC-SHA256 of the secret under a key derived from `AXL_SECRET_KEY` (a server secret the
/// database never holds, the same on every replica), so a copy of the database is no check
/// of the secret at all; without `AXL_SECRET_KEY`, PBKDF2 of the secret
/// ([`pbkdf2_realm_key`]).
async fn realm_key(state: &AppState) -> Vec<u8> {
    use hmac::{Hmac, Mac};
    let Some(secret) = state.config.ui_auth.secret() else {
        return Vec::new();
    };
    match &state.config.secret_key {
        Some(server_key) => {
            let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(
                &server_key.derive(b"axl ui session realm v1"),
            )
            .expect("HMAC takes a key of any length");
            mac.update(secret.as_bytes());
            mac.finalize().into_bytes().to_vec()
        }
        None => pbkdf2_realm_key(secret).await.to_vec(),
    }
}

/// The sign-in rules a session started under, for the session stored as `key`: the hex
/// HMAC-SHA256, under [`realm_key`] (derived from the admin secret; empty without one), of
/// the mode, the trusted header's name and `key`. A session is accepted only while the
/// server's rules give the same value, so one started with no sign-in, or under another
/// secret or header, is refused after the configuration changes (as a restart did when
/// sessions lived in memory). The stored value is no fast check of the secret.
pub(crate) async fn session_realm(state: &AppState, key: &str) -> String {
    use hmac::{Hmac, Mac};
    let auth = &state.config.ui_auth;
    let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(&realm_key(state).await)
        .expect("HMAC takes a key of any length");
    mac.update(b"axl-ui-realm\0");
    mac.update(auth.name().as_bytes());
    mac.update(b"\0");
    mac.update(auth.trusted_header().unwrap_or("").as_bytes());
    mac.update(b"\0");
    mac.update(key.as_bytes());
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Once per server (its first session read or start): deletes every stored session whose
/// realm its sign-in rules do not give (the realm depends only on the rules, not on the
/// server's address or cookie name, so servers on one database with the same rules never
/// delete each other's sessions; every server on one database must use the same rules), so a session revoked by a change of the admin secret,
/// mode or trusted header stays revoked if the change is undone. A failure is logged and
/// retried on the next request.
async fn sweep_foreign_sessions(state: &AppState) {
    let swept = state
        .ui
        .swept
        .get_or_try_init(|| async {
            let now = state.clock.now();
            for (key, realm) in state.store.ui_session_realms(now).await? {
                if !constant_time_eq(&realm, &session_realm(state, &key).await) {
                    state.store.delete_ui_session(&key).await?;
                }
            }
            Ok::<(), crate::store::StoreError>(())
        })
        .await;
    if let Err(e) = swept {
        eprintln!("axl: ui sessions of other sign-in rules not swept: {e}");
    }
}

/// Whether `value` has the shape of a session cookie (64 lowercase hex digits); anything
/// else is not looked up.
fn session_shaped(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The live session whose cookie value is `cookie`, if any. Its `last_seen` is written when
/// it is more than `LAST_SEEN_EVERY` old (a failed write is only logged).
async fn load_session(
    state: &AppState,
    cookie: &str,
    now: OffsetDateTime,
) -> StoreResult<Option<SessionCtx>> {
    if !session_shaped(cookie) {
        return Ok(None);
    }
    sweep_foreign_sessions(state).await;
    let key = ui_session_key(cookie);
    let Some(row) = state.store.ui_session(&key, now).await? else {
        return Ok(None);
    };
    // Started under other sign-in rules (none before a secret was set, another secret or
    // header): not a session here.
    // A row written by a server with other rules after this one swept: it goes too, so
    // undoing the change cannot bring it back.
    if !constant_time_eq(&row.realm, &session_realm(state, &key).await) {
        if let Err(e) = state.store.delete_ui_session(&key).await {
            eprintln!("axl: ui session of other sign-in rules not deleted: {e}");
        }
        return Ok(None);
    }
    let stale_before = now - LAST_SEEN_EVERY;
    if row.last_seen < stale_before
        && let Err(e) = state.store.touch_ui_session(&key, now, stale_before).await
    {
        eprintln!("axl: ui session last_seen not written: {e}");
    }
    Ok(Some(SessionCtx {
        id: cookie.to_string(),
        csrf: row.csrf,
        logout: true,
        notice: None,
        partial: false,
        scope: None,
    }))
}

/// Whether the session with cookie value `id` is still live (a live stream's recheck). A
/// store error counts as live: the stream's own reads fail meanwhile, and a blip must not
/// end every open page's stream.
pub(crate) async fn still_live(state: &AppState, id: &str) -> bool {
    load_session(state, id, state.clock.now())
        .await
        .map_or(true, |s| s.is_some())
}

/// 32 random bytes as hex.
fn random_hex() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("the OS random source is available");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Equality that takes the same time wherever the inputs differ (both sides are hashed
/// first, so length differences do not leak either). `embed::auth` checks CSRF with it.
pub(crate) fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (Sha256::digest(a.as_bytes()), Sha256::digest(b.as_bytes()));
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

pub fn routes(state: AppState) -> Router<AppState> {
    let session_state = state.clone();
    let signed_in = Router::new()
        .route("/ui", get(settings::landing))
        .route("/ui/", get(home::home))
        .route("/ui/home/attention", get(home::attention))
        .route("/ui/home/panel", get(home::panel))
        .route("/ui/pulse", get(views::pulse))
        .route("/ui/components", get(components::gallery::gallery))
        .route(
            "/ui/components/picker-search",
            get(components::gallery::picker_search),
        )
        .route("/ui/board", get(views::board))
        .route("/ui/board/columns", get(views::board_columns))
        .route("/ui/board/autonomy", get(views::board_autonomy))
        .route("/ui/board/density", get(views::set_density))
        .route("/ui/board/queue", get(queue::queue_page))
        .route("/ui/backlog", get(backlog::backlog_page))
        .route(
            "/ui/backlog/bulk",
            get(backlog::bulk_review).post(backlog::bulk_apply),
        )
        .route("/ui/tasks/{id}/plan-this", post(backlog::plan_this))
        .route("/ui/tasks/{id}/start", post(backlog::start))
        .route("/ui/tasks/{id}/backlog", post(backlog::move_to_backlog))
        .route("/ui/tasks/{id}/card", get(views::card_fragment))
        .route("/ui/activity", get(activity::activity))
        .route("/ui/history", get(activity::history_redirect))
        .route("/ui/usage", get(usage::usage_page))
        .route("/ui/metrics", get(process_metrics::metrics_page))
        .route("/ui/effects", get(effects::page))
        .route("/ui/effects/{id}/retry", post(effects::retry_dead))
        .route("/ui/engine", get(engine::engine_page))
        .route("/ui/engine/health", get(engine::engine_page))
        .route("/ui/engine/health/panel", get(engine::health_panel))
        .route("/ui/engine/activity", get(engine::activity_page))
        .route("/ui/engine/registry", get(engine::registry_page))
        .route("/ui/engine/registry/add", post(registry::add))
        .route("/ui/engine/registry/refresh", post(registry::refresh))
        .route(
            "/ui/engine/registry/switch",
            post(registry::registry_switch),
        )
        .route("/ui/engine/registry/approve", post(registry::approve))
        .route(
            "/ui/engine/registry/extension-switch",
            post(registry::extension_switch),
        )
        .route(
            "/ui/engine/registry/review-pending",
            post(registry::review_pending),
        )
        .route("/ui/engine/shadow", get(engine::shadow_redirect))
        .route("/ui/tasks", post(actions::create_task))
        .route("/ui/tasks/{id}", get(task_page::task_page))
        .route("/ui/tasks/{id}/fleet", post(fleet::run_on_fleet))
        .route("/ui/fleet", get(fleet::fleet_page))
        .route("/ui/fleet/connect", post(fleet::connect_node))
        .route("/ui/fleet/credentials", post(fleet::put_fleet_credential))
        .route(
            "/ui/fleet/credentials/bind",
            post(fleet::bind_fleet_credential),
        )
        .route(
            "/ui/fleet/credentials/unbind",
            post(fleet::unbind_fleet_credential),
        )
        .route("/ui/fleet/nodes/{id}/{action}", post(fleet::node_action))
        .route("/ui/runs/{id}", get(fleet::run_page))
        .route("/ui/runs/{id}/cancel", post(fleet::cancel_run))
        .route("/ui/runs/{id}/retry", post(fleet::retry_run))
        .route("/ui/tasks/{id}/children", get(views::children))
        .route("/ui/tasks/{id}/timeline", get(timeline::timeline))
        .route("/ui/tasks/{id}/post", post(actions::post_to_thread))
        .route(
            "/ui/tasks/{id}/limit-continue/cancel",
            post(actions::cancel_limit_continue),
        )
        .route("/ui/tasks/{id}/force-release", post(actions::force_release))
        .route(
            "/ui/tasks/{id}/wake",
            get(task_page::wake_panel).post(actions::force_wake),
        )
        .route(
            "/ui/stalls/{kind}/{id}/redispatch",
            post(actions::stall_redispatch),
        )
        .route(
            "/ui/stalls/{kind}/{id}/release",
            post(actions::stall_release),
        )
        .route("/ui/tasks/{id}/cancel", post(actions::cancel))
        .route("/ui/sessions/{id}/handoff", post(actions::hand_off))
        .route("/ui/handoffs/{id}", get(handoff::handoff_page))
        .route("/ui/handoffs/{id}/cancel", post(actions::cancel_handoff))
        .route("/ui/tasks/{id}/pr", post(actions::link_pr))
        .route("/ui/tasks/{id}/pr/unlink", post(actions::unlink_pr))
        .route("/ui/tasks/{id}/advance", post(actions::advance_stage))
        .route("/ui/tasks/{id}/mark-done", post(actions::mark_done))
        .route("/ui/tasks/{id}/recheck", post(actions::recheck))
        .route("/ui/tasks/{id}/merge", post(actions::merge_pr))
        .route("/ui/tasks/{id}/auto-merge", post(auto_merge::pause))
        .route("/ui/tasks/{id}/approval", post(auto_merge::approve))
        .route("/ui/tasks/{id}/merge/cancel", post(owner_merge::cancel))
        .route("/ui/delivery/banner", get(delivery::banner))
        .route("/ui/tasks/{id}/ack", post(actions::ack_task))
        .route("/ui/done/ack", post(actions::ack_done))
        .route("/ui/tasks/{id}/plan/approve", post(actions::approve_plan))
        .route("/ui/tasks/{id}/plan/stop", post(actions::stop_plan_auto))
        .route(
            "/ui/tasks/{id}/spec-change/approve",
            post(actions::approve_spec_change),
        )
        .route(
            "/ui/tasks/{id}/spec-change/reject",
            post(actions::reject_spec_change),
        )
        .route(
            "/ui/tasks/{id}/answer",
            post(actions::answer_human_question),
        )
        .route(
            "/ui/sources/pending/{id}/approve",
            post(actions::approve_source_install),
        )
        .route(
            "/ui/sources/pending/{id}/reject",
            post(actions::reject_source_install),
        )
        .route(
            "/ui/sources/updates/{id}/approve",
            post(actions::approve_source_update),
        )
        .route(
            "/ui/sources/updates/{id}/reject",
            post(actions::reject_source_update),
        )
        .route(
            "/ui/tasks/{id}/plan/changes",
            post(actions::request_plan_changes),
        )
        .route(
            "/ui/tasks/{id}/request/approve",
            post(actions::approve_request),
        )
        .route(
            "/ui/tasks/{id}/request/decline",
            post(actions::decline_request),
        )
        .route("/ui/tasks/{id}/request/reply", post(actions::reply_request))
        .route("/ui/tasks/{id}/projects", post(actions::add_project))
        .route("/ui/tasks/{id}/priority", post(actions::set_priority))
        .route("/ui/tasks/{id}/estimate", post(actions::revise_estimate))
        .route("/ui/tasks/{id}/rank", post(queue::set_rank))
        .route("/ui/tasks/{id}/related", post(actions::add_related))
        .route("/ui/tasks/{id}/parent", post(actions::move_under))
        .route(
            "/ui/tasks/{id}/related/{other}/remove",
            post(actions::remove_related),
        )
        .route("/ui/counters", get(transport::counters))
        .route("/ui/needs-you", get(needs::needs_fragment))
        .route("/ui/needs-you/rows", get(needs::needs_rows))
        .route("/ui/needs", get(needs::needs_page))
        .route("/ui/needs/hide", post(actions::needs_hide))
        .route("/ui/needs/unhide", post(actions::needs_unhide))
        .route("/ui/needs/merge", post(owner_merge::merge))
        .route("/ui/github-app/check", post(github_app::check_again))
        .route("/ui/inbox", get(activity::inbox_redirect))
        .route("/ui/inbox/{id}/archive", post(actions::archive))
        .route("/ui/inbox/{id}/dismiss", post(actions::dismiss))
        .route("/ui/messages", post(actions::send_message))
        .route("/ui/chat", get(chat::chat_list))
        .route("/ui/chat/rail", get(chat::rail))
        .route("/ui/chat/{agent}", get(chat::chat_page).post(chat::send))
        .route("/ui/chat/{agent}/head", get(chat::head))
        .route("/ui/chat/{agent}/messages", get(chat::messages))
        .route("/ui/projects", get(projects::projects))
        .route("/ui/projects/{id}", get(projects::project_page))
        .route("/ui/projects/{id}/rename", post(actions::rename_project))
        .route("/ui/projects/{id}/hidden", post(projects::set_hidden))
        .route(
            "/ui/projects/{id}/reprioritize",
            post(projects::reprioritize),
        )
        .route("/ui/projects/{id}/findings/{finding}", post(knowledge::act))
        .route("/ui/projects/{id}/docs/{finding}", get(knowledge::doc_page))
        .route(
            "/ui/projects/{id}/released-off",
            post(actions::released_off),
        )
        .route(
            "/ui/projects/{id}/autonomy/off",
            post(actions::autonomy_off),
        )
        .route(
            "/ui/projects/{id}/autonomy/wake-now",
            post(actions::autonomy_wake_now),
        )
        .route("/ui/projects/{id}/autonomy", get(admin::autonomy_panel))
        .route(
            "/ui/projects/{id}/delivery",
            post(actions::set_project_delivery),
        )
        .route("/ui/projects/{id}/hook", post(signals::create_hook))
        .route("/ui/projects/{id}/sources", post(task_sources::save))
        .route(
            "/ui/projects/{id}/jobs",
            get(standing_jobs::page).post(standing_jobs::create),
        )
        .route("/ui/projects/{id}/jobs/{job}", post(standing_jobs::update))
        .route(
            "/ui/projects/{id}/jobs/{job}/enabled",
            post(standing_jobs::set_enabled),
        )
        .route("/ui/projects/{id}/hook/rotate", post(signals::rotate_hook))
        .route("/ui/projects/{id}/hook/delete", post(signals::delete_hook))
        .route("/ui/settings/wake-pause", post(actions::set_wake_paused))
        .route("/ui/scope", post(nav::set_scope))
        .route("/ui/scope/controls", get(nav::scope_controls))
        .route("/ui/search", get(nav::search_page))
        .route("/ui/search/results", get(nav::search_results))
        .route("/ui/options/{kind}", get(options::options))
        .route("/ui/admin/health", get(admin_health::health_page))
        .route("/ui/settings", get(settings::settings_page))
        .route("/ui/settings/context", get(agent_context::page))
        .route("/ui/settings/context/switch", post(agent_context::switch))
        .route(
            "/ui/settings/context/plugin-answers/clear",
            post(agent_context::ask_again),
        )
        .route(
            "/ui/settings/context/sources",
            post(agent_context::add_source),
        )
        .route(
            "/ui/settings/context/sources/{action}",
            post(agent_context::source_action),
        )
        .route("/ui/settings/config-repo", get(config_repo::page))
        .route(
            "/ui/settings/config-repo/preview",
            post(config_repo::preview),
        )
        .route(
            "/ui/settings/config-repo/confirm",
            post(config_repo::confirm),
        )
        .route(
            "/ui/capabilities",
            get(capabilities::page).post(capabilities::save),
        )
        .route("/ui/offers", get(offers::page))
        .route("/ui/autonomy/notice", get(settings::autonomy_notice))
        .route("/ui/settings/set", post(settings::set_setting))
        .route("/ui/settings/reset", post(settings::reset_setting))
        .route("/ui/settings/undo", post(settings::undo_setting))
        .route(
            "/ui/settings/pending/{decision}",
            post(settings::decide_pending),
        )
        .route("/ui/settings/preview", post(settings::preview_setting))
        .route("/ui/settings/section", post(settings::save_section))
        .route(
            "/ui/settings/github/tokens",
            post(github_credentials::add_token),
        )
        .route(
            "/ui/settings/github/credentials/{id}/remove",
            post(github_credentials::remove_token),
        )
        .route("/ui/projects/{id}/adopt", post(actions::adopt_project))
        .route("/ui/projects/{id}/move", post(actions::move_project))
        .route("/ui/tokens", get(admin::tokens))
        .route("/ui/tokens/{id}/revoke", post(actions::revoke_token))
        .route(
            "/ui/tokens/{id}/scopes/grant",
            post(actions::grant_token_scope),
        )
        .route(
            "/ui/tokens/{id}/scopes/revoke",
            post(actions::revoke_token_scope),
        )
        .route("/ui/tokens/{id}/rename-host", post(actions::rename_host))
        .route("/ui/tokens/connect", post(connect::connect_machine))
        .route("/ui/tokens/pair", post(connect::pair_phone))
        .route("/ui/enrollments/pending", get(connect::pending_fragment))
        .route("/ui/enrollments/{id}/revoke", post(connect::revoke))
        .route("/ui/connect", get(connect::connect_page))
        .route("/ui/connect/lookup", post(connect::lookup))
        .route("/ui/connect/{id}/approve", post(connect::approve))
        .route("/ui/connect/{id}/deny", post(connect::deny))
        .route("/ui/move-grant", get(move_grant::page))
        .route("/ui/move-grant/lookup", post(move_grant::lookup))
        .route("/ui/move-grant/{id}/approve", post(move_grant::approve))
        .route("/ui/move-grant/{id}/deny", post(move_grant::deny))
        .route("/ui/live", get(live))
        .route("/ui/logout", post(logout))
        .merge(react::routes(state.clone()))
        .route_layer(middleware::from_fn_with_state(
            session_state,
            require_session,
        ));
    Router::new()
        .route("/ui/login", get(login_page).post(login))
        .route("/ui/static/{*file}", get(assets::asset))
        .route("/ui/manifest.webmanifest", get(assets::manifest))
        .route("/favicon.ico", get(assets::favicon))
        .merge(signed_in)
        .route_layer(middleware::from_fn_with_state(state, allowed_host))
        .route_layer(middleware::from_fn(security_headers))
}

/// With no UI sign-in, serves only requests for an allowlisted `Host` (421 otherwise), so a
/// hostile page cannot rebind its own name to this server and drive the UI.
async fn allowed_host(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if state.config.ui_auth == UiAuth::None {
        let host = req
            .headers()
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
            .or_else(|| req.uri().authority().map(|a| a.to_string()));
        if !host.is_some_and(|h| state.config.host_allowed(&h)) {
            return views::error_page(
                StatusCode::MISDIRECTED_REQUEST,
                "This host name is not allowed. Add it to AXL_ALLOWED_HOSTS.",
            );
        }
    }
    next.run(req).await
}

/// No framing, no inline script or style, and nothing loaded from other origins.
const PAGE_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; \
                        img-src 'self' data:; connect-src 'self'; base-uri 'none'; \
                        form-action 'self'; frame-ancestors 'none'";

/// An SVG image's own policy: it loads and runs nothing, but may style itself with the
/// `<style>` element it carries (the official Reyem Tech logo does, and a browser that
/// applies an image's CSP would otherwise draw it unstyled).
const SVG_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'";

async fn security_headers(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let svg = res
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v.as_bytes().starts_with(b"image/svg+xml"));
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(if svg { SVG_CSP } else { PAGE_CSP }),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    res
}

// ---------------------------------------------------------------- session middleware

/// The value of the cookie `name`, if sent.
fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(n, _)| *n == name)
        .map(|(_, value)| value)
}

/// The live UI session the request's cookie names, if any (never starts one): what
/// `embed::auth` maps to an ambient principal.
pub(crate) async fn live_session(
    state: &AppState,
    headers: &HeaderMap,
) -> StoreResult<Option<SessionCtx>> {
    match session_cookie(state, headers) {
        Some(id) => load_session(state, id, state.clock.now()).await,
        None => Ok(None),
    }
}

/// The identity a session started by this request records: the trusted header's user, or
/// `anonymous` when the UI has no sign-in.
fn started_identity(state: &AppState, headers: &HeaderMap) -> String {
    state
        .config
        .ui_auth
        .trusted_header()
        .and_then(|name| headers.get(name))
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or("anonymous")
        .to_string()
}

/// The page for a request whose session could not be read or written.
fn session_unavailable() -> Response {
    views::error_page(
        StatusCode::SERVICE_UNAVAILABLE,
        "Sessions are unavailable right now (the database did not answer). Try again shortly.",
    )
}

/// This server's session cookie's value, if sent.
fn session_cookie<'a>(state: &AppState, headers: &'a HeaderMap) -> Option<&'a str> {
    cookie_value(headers, state.ui.cookie())
}

/// A `Set-Cookie` for `name=value` under `/ui` (`HttpOnly`, `SameSite=Strict`, and `Secure`
/// when configured) lasting `max_age` seconds; 0 clears it.
pub(crate) fn ui_cookie(state: &AppState, name: &str, value: &str, max_age: i64) -> HeaderValue {
    let secure = if state.config.cookie_secure {
        "; Secure"
    } else {
        ""
    };
    HeaderValue::from_str(&format!(
        "{name}={value}; Path=/ui; HttpOnly; SameSite=Strict; Max-Age={max_age}{secure}"
    ))
    .expect("cookie names and hex values are valid header values")
}

fn session_set_cookie(state: &AppState, id: &str) -> HeaderValue {
    ui_cookie(state, state.ui.cookie(), id, SESSION_TTL.whole_seconds())
}

fn clear_cookie(state: &AppState) -> HeaderValue {
    ui_cookie(state, state.ui.cookie(), "", 0)
}

/// Whether the request carries the trusted-header-mode header (non-empty).
fn trusted(state: &AppState, headers: &HeaderMap) -> bool {
    state.config.ui_auth.trusted_header().is_some_and(|name| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| !v.trim().is_empty())
    })
}

/// Signed-in routes: loads the session (or starts one for a trusted-header request, or for
/// anyone when the UI has no sign-in) and sends anyone else to the login page. A non-GET
/// request is performed only with its session's CSRF token: one that just started a session
/// (its own was unknown) is sent back to retry ([`session_refreshed`]), and one whose token
/// is missing or does not match its live session is a 403 ([`csrf_refused`]; htmx also gets
/// `HX-Refresh`), so a stale tab reloads instead of failing every click.
/// A live stream that started a session tells its page to reload ([`SessionRenewed`]).
async fn require_session(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let now = state.clock.now();
    let mut session = match session_cookie(&state, req.headers()) {
        Some(id) => match load_session(&state, id, now).await {
            Ok(session) => session,
            Err(e) => {
                eprintln!("axl: ui session not read: {e}");
                return session_unavailable();
            }
        },
        None => None,
    };
    let mut new_cookie = None;
    let open = state.config.ui_auth == UiAuth::None;
    if session.is_none() && (open || trusted(&state, req.headers())) {
        let identity = started_identity(&state, req.headers());
        let ctx = match create_session(&state, &identity, now).await {
            Ok(ctx) => ctx,
            Err(e) => {
                eprintln!("axl: ui session not started: {e}");
                return session_unavailable();
            }
        };
        new_cookie = Some(session_set_cookie(&state, &ctx.id));
        session = Some(ctx);
    }
    let Some(mut session) = session else {
        return to_login(req.headers(), req.uri().path());
    };
    session.logout = !open;
    session.partial = transport::wants_content_only(req.headers(), req.method());
    session.scope = cookie_value(req.headers(), &state.ui.scope_cookie)
        .and_then(|v| v.parse::<crate::domain::ProjectId>().ok());
    let boost = transport::BoostFlags::of(req.headers(), req.method());
    let mut req = req;
    let mut clear_notice = None;
    let mut clear_wrote = None;
    let write = !matches!(*req.method(), Method::GET | Method::HEAD);
    if write {
        if let Some(cookie) = new_cookie {
            // Its token belongs to a session this server does not know, so it cannot match:
            // nothing is done, and the browser retries with the fresh session.
            return session_refreshed(&state, req.headers(), req.uri(), cookie);
        }
        let (ok, rebuilt) = csrf_ok(req, &session.csrf).await;
        if !ok {
            // A live session, but not this page's token (a tab left open across a session
            // renewal, or a forged request): a 403, and nothing is done. An htmx page also
            // reloads (`HX-Refresh`) with a one-shot notice, so a stale tab heals on its first
            // refused click.
            return csrf_refused(&state, rebuilt.headers());
        }
        req = rebuilt;
    } else if !req.headers().contains_key("hx-request")
        && req.uri().path() != "/ui/live"
        && cookie_value(req.headers(), &state.ui.notice_cookie).is_some()
    {
        // The page after a refresh shows the notice once.
        session.notice = Some(SESSION_REFRESHED);
        clear_notice = Some(ui_cookie(&state, &state.ui.notice_cookie, "", 0));
    }
    if !write
        && !req.headers().contains_key("hx-request")
        && req.uri().path() != "/ui/live"
        && cookie_value(req.headers(), &state.ui.wrote_cookie).is_some()
    {
        // The full page after an owner write: its counts may have changed without an event.
        state.ui.pulse.invalidate();
        clear_wrote = Some(ui_cookie(&state, &state.ui.wrote_cookie, "", 0));
    }
    // A background GET (the live stream) that started a fresh session: the page that opened
    // it holds the old session's CSRF token, so `live` tells it to reload first.
    if new_cookie.is_some() && background_get(req.headers(), req.uri().path()) {
        req.extensions_mut().insert(SessionRenewed);
    }
    req.extensions_mut().insert(session);
    // An htmx request that started a fresh session (an expired one, a restart): the page's
    // CSRF token belongs to the old session, so its next POST would be refused. Reload it.
    let renewed_under_htmx = new_cookie.is_some() && req.headers().contains_key("hx-request");
    // An owner action may change what autonomy shows (a setting, the wake-up pause, the kill
    // switch, a task's status): while it runs autonomy is read live, and once it is done the
    // status snapshot is published again before the response goes out, so the page after a
    // click never shows the state from before it.
    let mut res = if matches!(*req.method(), Method::GET | Method::HEAD) {
        next.run(req).await
    } else {
        state.autonomy.changing(next.run(req)).await
    };
    let wrote = (write && (res.status().is_success() || res.status().is_redirection()))
        .then(|| ui_cookie(&state, &state.ui.wrote_cookie, "1", 5));
    for cookie in [new_cookie, clear_notice, clear_wrote, wrote]
        .into_iter()
        .flatten()
    {
        res.headers_mut().append(header::SET_COOKIE, cookie);
    }
    transport::finish_boosted(&mut res, boost);
    if renewed_under_htmx {
        res.headers_mut()
            .insert("hx-refresh", HeaderValue::from_static("true"));
    }
    res
}

/// Marks a background GET (`background_get`) that started a fresh session: the page behind it
/// must reload to pick up the new session's CSRF token (`live` sends `reload` first).
#[derive(Debug, Clone, Copy)]
pub(crate) struct SessionRenewed;

/// Whether a GET is made by a page in the background rather than by a navigation or htmx:
/// the live stream (`/ui/live`, or anything asking for `text/event-stream`). Such a request
/// cannot carry `HX-Refresh`, so a renewed session is announced in the stream instead.
fn background_get(headers: &HeaderMap, path: &str) -> bool {
    path == "/ui/live"
        || headers
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|a| a.contains("text/event-stream"))
}

/// A non-GET request whose CSRF token does not match its live session (or is missing): a
/// 403, and nothing is performed. The one-shot notice is set, so the next page says the
/// session was refreshed; an htmx page also gets `HX-Refresh`, so it reloads with the
/// session's current token instead of failing every later click.
fn csrf_refused(state: &AppState, headers: &HeaderMap) -> Response {
    let mut res = views::error_page(StatusCode::FORBIDDEN, "Missing or invalid CSRF token.");
    if headers.contains_key("hx-request") {
        res.headers_mut()
            .insert("hx-refresh", HeaderValue::from_static("true"));
    }
    let notice = ui_cookie(state, &state.ui.notice_cookie, "1", 60);
    res.headers_mut().append(header::SET_COOKIE, notice);
    res
}

/// Where a refused form goes back to: a same-origin `Referer` under `/ui`, else the overview.
fn back_to(headers: &HeaderMap, uri: &axum::http::Uri) -> String {
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| uri.authority().map(|a| a.to_string()));
    host.and_then(|host| same_origin_back(headers, &host))
        .unwrap_or_else(|| "/ui/".to_string())
}

/// A non-GET request whose session was unknown (a fresh one was just started): a 303 back to
/// the page it came from (a same-origin `Referer` under `/ui`, else the overview) with a
/// one-shot notice, or for htmx a 409 with `HX-Refresh: true` so the page reloads with the new
/// session's token. Either way the fresh session's cookie is set and nothing is performed.
fn session_refreshed(
    state: &AppState,
    headers: &HeaderMap,
    uri: &axum::http::Uri,
    session_cookie: HeaderValue,
) -> Response {
    let mut res = if headers.contains_key("hx-request") {
        let mut res = StatusCode::CONFLICT.into_response();
        res.headers_mut()
            .insert("hx-refresh", HeaderValue::from_static("true"));
        res
    } else {
        Redirect::to(&back_to(headers, uri)).into_response()
    };
    let notice = ui_cookie(state, &state.ui.notice_cookie, "1", 60);
    res.headers_mut().append(header::SET_COOKIE, session_cookie);
    res.headers_mut().append(header::SET_COOKIE, notice);
    res
}

/// The path and query of the request's `Referer` when it is an http(s) URL on `host` (the
/// request's own `Host`) under `/ui`; `None` otherwise, so it cannot be an open redirect.
pub(crate) fn same_origin_back(headers: &HeaderMap, host: &str) -> Option<String> {
    let referer = headers.get(header::REFERER)?.to_str().ok()?;
    let rest = referer
        .strip_prefix("https://")
        .or_else(|| referer.strip_prefix("http://"))?;
    let slash = rest.find('/')?;
    let (authority, target) = rest.split_at(slash);
    if !authority.eq_ignore_ascii_case(host) {
        return None;
    }
    let target = target.split('#').next().unwrap_or_default();
    let path = target.split('?').next().unwrap_or_default();
    let under_ui = path == "/ui" || path.starts_with("/ui/");
    let clean = !target.chars().any(|c| c == '\\' || c.is_control());
    (under_ui && clean).then(|| target.to_string())
}

/// Not signed in: a 303 to the login page, or for htmx requests a 401 with `HX-Redirect`
/// (so a fragment swap does not paste the login page into the board).
///
/// Only the two approval pages (`CONNECT_PATH` and the `axl move` grant page) are carried over
/// as `?next=`, so signing in returns there; every other page lands on `/ui` (the default
/// view).
fn to_login(headers: &HeaderMap, path: &str) -> Response {
    let target = match safe_next(path) {
        Some(next) => format!("/ui/login?next={next}"),
        None => "/ui/login".to_string(),
    };
    if headers.contains_key("hx-request") {
        let mut res = StatusCode::UNAUTHORIZED.into_response();
        res.headers_mut().insert(
            "hx-redirect",
            HeaderValue::from_str(&target).expect("static path"),
        );
        return res;
    }
    Redirect::to(&target).into_response()
}

/// The path a sign-in may return to: exactly `/ui/connect` or `/ui/move-grant` (neither takes
/// a query string; the code is typed on the page). Anything else (another path, an absolute
/// URL, a query, a suffix) is ignored, so `next` cannot be used as an open redirect.
fn safe_next(raw: &str) -> Option<&'static str> {
    [connect::CONNECT_PATH, crate::http::admin::GRANT_PATH]
        .into_iter()
        .find(|p| *p == raw)
}

/// Checks the `X-CSRF-Token` header, else the `csrf` field of a urlencoded form body (the
/// body is buffered and put back for the handler).
async fn csrf_ok(req: Request, expected: &str) -> (bool, Request) {
    if let Some(token) = req
        .headers()
        .get("x-csrf-token")
        .and_then(|v| v.to_str().ok())
    {
        let ok = constant_time_eq(token, expected);
        return (ok, req);
    }
    let is_form = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("application/x-www-form-urlencoded"));
    if !is_form {
        return (false, req);
    }
    let (parts, body) = req.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, FORM_LIMIT).await else {
        return (false, Request::from_parts(parts, Body::empty()));
    };
    let token = serde_urlencoded::from_bytes::<Vec<(String, String)>>(&bytes)
        .ok()
        .and_then(|fields| fields.into_iter().find(|(k, _)| k == "csrf"))
        .map(|(_, v)| v);
    let ok = token.is_some_and(|t| constant_time_eq(&t, expected));
    (ok, Request::from_parts(parts, Body::from(bytes)))
}

// ---------------------------------------------------------------- login / logout

#[derive(Deserialize)]
struct LoginQuery {
    #[serde(default)]
    next: String,
}

async fn login_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<LoginQuery>,
) -> Response {
    let now = state.clock.now();
    let next = safe_next(&query.next);
    let signed_in = match session_cookie(&state, &headers) {
        Some(id) => matches!(load_session(&state, id, now).await, Ok(Some(_))),
        None => false,
    };
    if state.config.ui_auth == UiAuth::None || signed_in {
        return Redirect::to(next.unwrap_or("/ui")).into_response();
    }
    views::login_page(StatusCode::OK, None, next)
}

#[derive(Deserialize)]
struct LoginForm {
    #[serde(default)]
    secret: String,
    #[serde(default)]
    next: String,
}

async fn login(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: Extensions,
    Form(form): Form<LoginForm>,
) -> Response {
    let now = state.clock.now();
    let next = safe_next(&form.next);
    if state.config.ui_auth == UiAuth::None {
        return Redirect::to(next.unwrap_or("/ui")).into_response();
    }
    let ip = client_ip(
        &headers,
        &extensions,
        state.config.trusted_proxy_header.as_deref(),
    );
    if let Err(retry_after) = state
        .ui
        .login_limit
        .check(state.store.as_ref(), &ip.to_string(), now)
        .await
    {
        let mut res = views::login_page(
            StatusCode::TOO_MANY_REQUESTS,
            Some("Too many login attempts. Wait a minute and try again."),
            next,
        );
        res.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(retry_after));
        return res;
    }
    let Some(secret) = state.config.ui_auth.secret() else {
        return views::login_page(
            StatusCode::UNAUTHORIZED,
            Some("Sign in through your auth proxy; no admin secret is configured."),
            next,
        );
    };
    if !constant_time_eq(&form.secret, secret) {
        return views::login_page(StatusCode::UNAUTHORIZED, Some("Wrong admin secret."), next);
    }
    // A fresh session id on every sign-in; a session the browser already carried ends, so a
    // cookie planted before the sign-in never becomes a signed-in one.
    if let Some(old) = session_cookie(&state, &headers).filter(|v| session_shaped(v))
        && let Err(e) = state.store.delete_ui_session(&ui_session_key(old)).await
    {
        eprintln!("axl: previous ui session not ended at sign-in: {e}");
    }
    let ctx = match create_session(&state, "admin", now).await {
        Ok(ctx) => ctx,
        Err(e) => {
            eprintln!("axl: ui session not started: {e}");
            return session_unavailable();
        }
    };
    let mut res = Redirect::to(next.unwrap_or("/ui")).into_response();
    res.headers_mut()
        .insert(header::SET_COOKIE, session_set_cookie(&state, &ctx.id));
    res
}

async fn logout(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
) -> Response {
    if let Err(e) = state
        .store
        .delete_ui_session(&ui_session_key(&session.id))
        .await
    {
        // The session is still live on the server: say so rather than pretend.
        eprintln!("axl: ui session not ended at logout: {e}");
        return session_unavailable();
    }
    let mut res = Redirect::to("/ui/login").into_response();
    res.headers_mut()
        .insert(header::SET_COOKIE, clear_cookie(&state));
    res
}

// ---------------------------------------------------------------- live stream

/// SSE for every open UI page. Per bus event it sends (see `views::live_frames`):
/// `task-<id>` with the re-rendered card of the affected top-level task (htmx `sse-swap`s it
/// in place), `board` when a top-level task may have changed column (the board re-fetches
/// its columns) and `overview` for anything (the overview re-fetches its panel). A lagging
/// subscriber gets `board` and `overview`. The stream ends when the server shuts down, and
/// when its session is logged out or expires (checked before every event and every
/// `LIVE_SESSION_RECHECK`).
async fn live(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    renewed: Option<Extension<SessionRenewed>>,
) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>>> {
    // Subscribe before responding, so nothing published after this request is missed.
    let rx = state.bus.subscribe();
    // The top bar's pushes, computed once for every tab; the latest goes out first.
    let (pulse_rx, latest) = state.ui.pulse.subscribe(&state);
    let shutdown = state.shutdown.clone();
    let mut recheck = tokio::time::interval(LIVE_SESSION_RECHECK);
    recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Counted while the stream lives: dropped when it ends or the page goes away.
    let counted = state.metrics.sse_subscriber(crate::metrics::SseStream::Ui);
    let init = (rx, pulse_rx, recheck, state, session.id, counted);
    // The stream's first event carries the session's CSRF token, so a page holding another
    // one catches up (static/app.js reloads it, or a page with a draft adopts the token):
    // `reload` when this stream started a fresh session (a restart, an expiry), else
    // `session`, for a tab that reconnects with a cookie another tab already renewed. The
    // stream is same-origin and bound to the session's own cookie, so the token goes to that
    // session's pages only.
    let word = if renewed.is_some() {
        "reload"
    } else {
        "session"
    };
    let reload: Option<views::Frames> = Some(vec![(word.to_string(), session.csrf.clone())]);
    let csrf = session.csrf.clone();
    let first: Vec<views::Frames> = reload
        .into_iter()
        .chain(latest.map(|p| (*p).clone()))
        .collect();
    let stream = futures_util::stream::iter(first)
        .chain(futures_util::stream::unfold(
            init,
            move |(mut rx, mut pulse_rx, mut recheck, state, id, counted)| {
                let shutdown = shutdown.clone();
                async move {
                    loop {
                        let received = tokio::select! {
                            received = rx.recv() => received,
                            changed = pulse_rx.changed() => {
                                if changed.is_err() {
                                    continue;
                                }
                                if !still_live(&state, &id).await {
                                    return None;
                                }
                                let push = pulse_rx.borrow_and_update().clone();
                                let frames = push.map(|p| (*p).clone()).unwrap_or_default();
                                return Some((frames, (rx, pulse_rx, recheck, state, id, counted)));
                            }
                            _ = recheck.tick() => {
                                // Ends the stream once the session is gone.
                                if !still_live(&state, &id).await {
                                    return None;
                                }
                                continue;
                            }
                            () = shutdown.wait() => return None,
                        };
                        // Logged out or expired since the stream opened: send nothing more.
                        if !still_live(&state, &id).await {
                            return None;
                        }
                        let frames = match received {
                            Ok(event) => views::live_frames(&state, &event).await,
                            Err(RecvError::Lagged(_)) => views::refresh_frames(),
                            Err(RecvError::Closed) => return None,
                        };
                        return Some((frames, (rx, pulse_rx, recheck, state, id, counted)));
                    }
                }
            },
        ))
        .flat_map(move |frames| {
            // A card's Stop form carries a placeholder token: this stream is the session's
            // own, so its token goes in here, never into the shared render.
            let csrf = csrf.clone();
            futures_util::stream::iter(frames.into_iter().map(move |(name, data)| {
                let data = if data.contains(views::CSRF_PLACEHOLDER) {
                    data.replace(views::CSRF_PLACEHOLDER, &csrf)
                } else {
                    data
                };
                Ok(SseEvent::default().event(name).data(data))
            }))
        });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_eq_compares_values() {
        assert!(constant_time_eq("s3cret", "s3cret"));
        assert!(!constant_time_eq("s3cret", "s3creT"));
        assert!(!constant_time_eq("s3cret", "s3cre"));
        assert!(!constant_time_eq("", "x"));
    }

    #[test]
    fn reads_a_named_cookie() {
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            HeaderValue::from_static("a=1; axl_ui_0a1b2c3d=abc; b=2"),
        );
        assert_eq!(cookie_value(&h, "axl_ui_0a1b2c3d"), Some("abc"));
        assert_eq!(cookie_value(&h, "axl_ui"), None);
        h.insert(
            header::COOKIE,
            HeaderValue::from_static("axl_ui_0a1b2c3dx=abc"),
        );
        assert_eq!(cookie_value(&h, "axl_ui_0a1b2c3d"), None);
    }

    #[test]
    fn cookie_names_are_per_server_and_stable() {
        let a = cookie_name("127.0.0.1:7420".parse().unwrap(), None);
        let b = cookie_name("127.0.0.1:7421".parse().unwrap(), None);
        assert_ne!(a, b);
        assert_eq!(a, cookie_name("127.0.0.1:7420".parse().unwrap(), None));
        assert_ne!(
            a,
            cookie_name(
                "127.0.0.1:7420".parse().unwrap(),
                Some("https://axle.example")
            )
        );
        assert!(
            a.starts_with("axl_ui_") && a.len() == "axl_ui_".len() + 8,
            "{a}"
        );
    }

    #[test]
    fn sends_back_only_to_same_origin_ui_paths() {
        let back = |referer: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::REFERER, HeaderValue::from_str(referer).unwrap());
            same_origin_back(&h, "127.0.0.1:7420")
        };
        assert_eq!(
            back("http://127.0.0.1:7420/ui/tasks/abc?x=1#plan").as_deref(),
            Some("/ui/tasks/abc?x=1")
        );
        assert_eq!(back("https://127.0.0.1:7420/ui").as_deref(), Some("/ui"));
        assert_eq!(back("http://127.0.0.1:7421/ui/board"), None, "another port");
        assert_eq!(back("http://evil.example/ui/board"), None);
        assert_eq!(back("http://user@127.0.0.1:7420/ui/"), None);
        assert_eq!(back("http://127.0.0.1:7420/v1/tasks"), None, "outside /ui");
        assert_eq!(back("http://127.0.0.1:7420/uix"), None);
        assert_eq!(back("http://127.0.0.1:7420"), None);
        assert_eq!(back("/ui/board"), None, "not absolute");
        assert_eq!(back("javascript:alert(1)"), None);
        assert_eq!(back("http://127.0.0.1:7420/ui/\\evil.example"), None);
    }

    #[test]
    fn only_session_shaped_cookies_are_looked_up() {
        assert!(session_shaped(&random_hex()));
        assert!(!session_shaped(""));
        assert!(!session_shaped(&"A".repeat(64)));
        assert!(!session_shaped(&"a".repeat(63)));
        assert!(!session_shaped(&"g".repeat(64)));
    }
}
