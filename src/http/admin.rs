//! Owner-only admin endpoints for `axl move` (`docs/superpowers/specs/2026-11-29-move-design.md`):
//!
//! - `GET /v1/admin/info`: version, migrations, record counts and whether the server is
//!   empty enough to import into;
//! - `GET /v1/admin/export`: the whole server as an archive (`crate::archive`), streamed;
//! - `POST /v1/admin/import`: loads an archive into an empty server in one transaction;
//! - `POST /v1/admin/grant/start` and `/grant/poll`: the owner grant, the device-style
//!   browser approval `axl login` uses, approved at `/ui/move-grant` by whoever can sign in
//!   to the UI.
//!
//! - `GET /v1/admin/backup`: a copy of the SQLite database file (`super::backup`), for
//!   `axl db backup`;
//! - `POST /v1/admin/host/rename`: renames one machine's agents to a new host name
//!   (`docs/superpowers/specs/2026-11-29-machine-names-design.md`), for `axl host rename`.
//! - `/v1/admin/github*`: GitHub credentials for `axl github` (`super::forge_admin`).
//! - `/v1/admin/registry*`: extension registries for `axl registry`
//!   (`super::registry_admin`), behind the same `github` grant.
//! - `/v1/admin/sources*`: agent context sources for `axl sources`
//!   (`super::sources_admin`), behind the same `github` grant.
//! - `/v1/admin/config*`: the workspace config repo for `axl config bind|status|sync`
//!   (`super::config_admin`), behind the same `github` grant.
//!
//! A grant carries its purpose: a `move` grant opens every owner route, and each narrower
//! grant (`host-rename`, `backup`, `github`, `effects`) opens only its named routes (none can
//! export or import).
//!
//! Owner auth is never an agent token. A request is the owner's when it carries a live
//! owner grant (`Authorization: Bearer axlo_…`) or the server's admin secret
//! (`X-Axl-Admin-Secret`, only when `AXL_ADMIN_SECRET` is set). Grants last an hour and are
//! stored as SHA-256 hashes only (`admin_grants`), like the request's codes, so a request
//! started on one replica is approved, polled and used on any other.

use std::sync::Arc;

use axum::Extension;
use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::enroll::{client_ip, no_store};
use super::{ApiError, AppState};
use crate::archive::{ArchiveReader, ChannelSink, LineReader};
use crate::config::Backend;
use crate::store::archive::{ArchiveFault, ImportOutcome, ImportPlan, MergeOptions, blocking_rows};
use crate::store::{AdminGrantPolled, AdminGrantRow, Store, StoreError};

pub use crate::shared::protocol::{SECRET_HEADER, not_empty_text};

/// Prefix of an owner grant, so it can never be mistaken for an agent token (`axl_…`).
pub const GRANT_PREFIX: &str = "axlo_";
/// How long an approved grant works.
pub const GRANT_TTL: Duration = Duration::hours(1);
/// How long a grant request waits for approval.
pub const REQUEST_TTL: Duration = Duration::minutes(10);
/// The poll interval the CLI is told to use, in seconds.
pub const POLL_INTERVAL: u64 = 7;
/// Where the owner approves a grant.
pub const GRANT_PATH: &str = "/ui/move-grant";

const USER_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTVWXYZ23456789";

fn sha256_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn random_hex(n: usize) -> String {
    let mut bytes = vec![0u8; n];
    getrandom::fill(&mut bytes).expect("the OS random source is available");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn random_user_code() -> String {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).expect("the OS random source is available");
    let chars: String = bytes
        .iter()
        .map(|b| USER_ALPHABET[(*b as usize) % USER_ALPHABET.len()] as char)
        .collect();
    format!("{}-{}", &chars[..4], &chars[4..])
}

/// A code as typed: upper case, no spaces, dash optional.
fn normalise_user_code(raw: &str) -> String {
    let c: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if c.len() == 8 {
        format!("{}-{}", &c[..4], &c[4..])
    } else {
        c
    }
}

/// Equality that takes the same time wherever the inputs differ.
fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (Sha256::digest(a.as_bytes()), Sha256::digest(b.as_bytes()));
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// What an owner grant was asked for, shown on the approval page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantPurpose {
    /// `axl move`: export and import every record (and anything a lesser grant may do).
    Move,
    /// `axl host rename`: rename one machine's agents, nothing else.
    HostRename,
    /// `axl db backup`: download a copy of the database (`GET /v1/admin/backup`), nothing
    /// else.
    Backup,
    /// `axl github …`: store, check, revoke and inspect GitHub credentials
    /// (`/v1/admin/github*`, `super::forge_admin`), nothing else.
    Github,
    /// `axl effects`: inspect stuck effects and request an audited manual retry, nothing else.
    Effects,
}

impl GrantPurpose {
    fn parse(raw: &str) -> Self {
        match raw.trim() {
            "host-rename" => Self::HostRename,
            "backup" => Self::Backup,
            "github" => Self::Github,
            "effects" => Self::Effects,
            _ => Self::Move,
        }
    }

    /// As stored in `admin_grants.purpose`.
    fn as_str(self) -> &'static str {
        match self {
            Self::Move => "move",
            Self::HostRename => "host-rename",
            Self::Backup => "backup",
            Self::Github => "github",
            Self::Effects => "effects",
        }
    }
}

/// A pending request as the approval page shows it.
#[derive(Debug, Clone)]
pub struct GrantCard {
    pub id: Uuid,
    pub purpose: GrantPurpose,
    pub host: String,
    pub ip: Option<String>,
    pub created_at: OffsetDateTime,
    pub expires_at: OffsetDateTime,
}

pub struct GrantStart {
    pub device_code: String,
    pub user_code: String,
    pub expires_in: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum GrantPoll {
    Pending,
    Denied,
    Expired,
    Grant(String),
}

/// Owner grants for `axl move`: requested by the CLI, approved in the UI, kept in the
/// store (`admin_grants`, hashes only) so every replica sees the same requests and grants.
pub struct AdminGrants {
    store: Arc<dyn Store>,
}

impl AdminGrants {
    pub fn new(store: Arc<dyn Store>) -> Self {
        Self { store }
    }

    /// A new `axl move` request from `host`.
    pub async fn start(
        &self,
        host: &str,
        ip: Option<String>,
        now: OffsetDateTime,
    ) -> Result<GrantStart, StoreError> {
        self.start_for(GrantPurpose::Move, host, ip, now).await
    }

    /// A new request from `host` for `purpose`.
    pub async fn start_for(
        &self,
        purpose: GrantPurpose,
        host: &str,
        ip: Option<String>,
        now: OffsetDateTime,
    ) -> Result<GrantStart, StoreError> {
        let row = AdminGrantRow {
            id: Uuid::now_v7(),
            purpose: purpose.as_str().to_string(),
            host: host.chars().take(64).collect(),
            ip,
            created_at: now,
            expires_at: now + REQUEST_TTL,
        };
        loop {
            let device_code = random_hex(32);
            let user_code = random_user_code();
            match self
                .store
                .create_admin_grant(&row, &sha256_hex(&device_code), &sha256_hex(&user_code))
                .await
            {
                Ok(()) => {
                    return Ok(GrantStart {
                        device_code,
                        user_code,
                        expires_in: REQUEST_TTL.whole_seconds() as u64,
                    });
                }
                // A user code still held by another request: draw again.
                Err(StoreError::Database(sqlx::Error::Database(d))) if d.is_unique_violation() => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// The pending, unexpired request with this user code.
    pub async fn lookup(
        &self,
        user_code: &str,
        now: OffsetDateTime,
    ) -> Result<Option<GrantCard>, StoreError> {
        let hash = sha256_hex(&normalise_user_code(user_code));
        Ok(self
            .store
            .pending_admin_grant(&hash, now)
            .await?
            .map(|r| GrantCard {
                id: r.id,
                purpose: GrantPurpose::parse(&r.purpose),
                host: r.host,
                ip: r.ip,
                created_at: r.created_at,
                expires_at: r.expires_at,
            }))
    }

    /// Approves or denies a pending, unexpired request; `false` if it is neither.
    pub async fn decide(
        &self,
        id: Uuid,
        approve: bool,
        now: OffsetDateTime,
    ) -> Result<bool, StoreError> {
        self.store.decide_admin_grant(id, approve, now).await
    }

    /// The CLI's poll: once approved, the grant itself, exactly once.
    pub async fn poll(
        &self,
        device_code: &str,
        now: OffsetDateTime,
    ) -> Result<GrantPoll, StoreError> {
        let grant = format!("{GRANT_PREFIX}{}", random_hex(32));
        Ok(
            match self
                .store
                .poll_admin_grant(
                    &sha256_hex(device_code),
                    &sha256_hex(&grant),
                    now + GRANT_TTL,
                    now,
                )
                .await?
            {
                AdminGrantPolled::Pending => GrantPoll::Pending,
                AdminGrantPolled::Denied => GrantPoll::Denied,
                AdminGrantPolled::Expired => GrantPoll::Expired,
                AdminGrantPolled::Issued(_) => GrantPoll::Grant(grant),
            },
        )
    }

    /// Whether `presented` is a live `move` grant (the one that opens every owner route).
    pub async fn verify(&self, presented: &str, now: OffsetDateTime) -> bool {
        self.verify_for(presented, now, &[GrantPurpose::Move]).await
    }

    /// Whether `presented` is a live grant for one of `accept`. A store error refuses it.
    pub async fn verify_for(
        &self,
        presented: &str,
        now: OffsetDateTime,
        accept: &[GrantPurpose],
    ) -> bool {
        if !presented.starts_with(GRANT_PREFIX) {
            return false;
        }
        match self
            .store
            .admin_grant_purpose(&sha256_hex(presented), now)
            .await
        {
            Ok(Some(p)) => accept.contains(&GrantPurpose::parse(&p)),
            Ok(None) => false,
            Err(e) => {
                eprintln!("axl: owner grant check failed: {e}");
                false
            }
        }
    }
}

pub fn routes(state: AppState) -> Router<AppState> {
    let owner = Router::new()
        .route("/admin/info", get(info))
        .route("/admin/export", get(export))
        .route("/admin/import", post(import))
        .route(
            "/admin/findings/embeddings/{provider}/key",
            axum::routing::put(super::embeddings_admin::put_key)
                .delete(super::embeddings_admin::delete_key),
        )
        .route_layer(middleware::from_fn_with_state(state.clone(), require_owner));
    let rename = Router::new()
        .route("/admin/host/rename", post(host_rename))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_rename_owner,
        ));
    let backup = Router::new()
        .route("/admin/backup", get(super::backup::backup))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_backup_owner,
        ));
    let effects = super::effects_admin::routes().route_layer(middleware::from_fn_with_state(
        state.clone(),
        require_effects_owner,
    ));
    let github = super::forge_admin::routes()
        .merge(super::registry_admin::routes())
        .merge(super::sources_admin::routes())
        .merge(super::config_admin::routes())
        .route_layer(middleware::from_fn_with_state(state, require_github_owner));
    Router::new()
        .route("/admin/grant/start", post(grant_start))
        .route("/admin/grant/poll", post(grant_poll))
        .merge(owner)
        .merge(rename)
        .merge(backup)
        .merge(effects)
        .merge(github)
        .layer(middleware::map_response(no_store))
}

/// The owner as the admin routes recognise them.
#[derive(Debug, Clone, Copy)]
pub struct Owner;

fn owner_required(status: StatusCode, message: &str) -> Response {
    ApiError::new(status, message).into_response()
}

/// Accepts a live owner grant or the admin secret, nothing else: an agent token is refused
/// with 403 so the caller knows the token was seen and is the wrong kind.
pub async fn require_owner(State(state): State<AppState>, req: Request, next: Next) -> Response {
    owner_gate(&state, req, next, &[GrantPurpose::Move]).await
}

/// As `require_owner`, also accepting a `host-rename` grant.
pub async fn require_rename_owner(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    owner_gate(
        &state,
        req,
        next,
        &[GrantPurpose::Move, GrantPurpose::HostRename],
    )
    .await
}

/// As `require_owner`, also accepting a `backup` grant.
pub async fn require_backup_owner(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    owner_gate(
        &state,
        req,
        next,
        &[GrantPurpose::Move, GrantPurpose::Backup],
    )
    .await
}

/// As `require_owner`, also accepting a `github` grant.
pub async fn require_github_owner(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    owner_gate(
        &state,
        req,
        next,
        &[GrantPurpose::Move, GrantPurpose::Github],
    )
    .await
}

/// As `require_owner`, also accepting an `effects` grant.
pub async fn require_effects_owner(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    owner_gate(
        &state,
        req,
        next,
        &[GrantPurpose::Move, GrantPurpose::Effects],
    )
    .await
}

async fn owner_gate(
    state: &AppState,
    mut req: Request,
    next: Next,
    accept: &[GrantPurpose],
) -> Response {
    let now = state.clock.now();
    let headers = req.headers();
    let secret_ok = match (
        state.config.ui_auth.secret(),
        headers.get(SECRET_HEADER).and_then(|v| v.to_str().ok()),
    ) {
        (Some(want), Some(got)) => constant_time_eq(want.trim(), got.trim()),
        _ => false,
    };
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, t)| t.trim().to_string());
    let grant_ok = match bearer.as_deref() {
        Some(t) if !secret_ok => state.admin_grants.verify_for(t, now, accept).await,
        _ => false,
    };
    if !(secret_ok || grant_ok) {
        let wrong_kind = bearer.is_some_and(|t| !t.starts_with(GRANT_PREFIX));
        return if wrong_kind {
            owner_required(
                StatusCode::FORBIDDEN,
                "owner required: an agent token cannot export or import; approve an owner \
                 grant (axl move) or send the admin secret",
            )
        } else {
            owner_required(StatusCode::UNAUTHORIZED, "owner required")
        };
    }
    req.extensions_mut().insert(Owner);
    next.run(req).await
}

fn backend_name(state: &AppState) -> &'static str {
    match state.config.backend {
        Backend::Sqlite(_) => "sqlite",
        Backend::Postgres(_) => "postgres",
    }
}

async fn info(State(state): State<AppState>, Extension(_): Extension<Owner>) -> Response {
    let schema = match state.store.archive_schema().await {
        Ok(s) => s,
        Err(e) => return ApiError::internal(e).into_response(),
    };
    let counts = match state.store.archive_counts().await {
        Ok(c) => c,
        Err(e) => return ApiError::internal(e).into_response(),
    };
    let blocking = blocking_rows(&counts);
    Json(json!({
        "axle_version": crate::archive::AXLE_VERSION,
        "format_version": crate::archive::FORMAT_VERSION,
        "backend": backend_name(&state),
        "migrations": schema.migrations,
        "counts": counts,
        "empty": blocking.is_empty(),
        "blocking": blocking,
        "import_modes": IMPORT_MODES,
    }))
    .into_response()
}

async fn export(State(state): State<AppState>, Extension(_): Extension<Owner>) -> Response {
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let store = state.store.clone();
    let mut sink = ChannelSink::new(tx, backend_name(&state), state.clock.now());
    tokio::spawn(async move {
        match store.archive_export(&mut sink).await {
            Ok(()) => {
                let _ = sink.finish().await;
            }
            Err(e) => {
                eprintln!("axl: export failed: {e}");
                sink.fail(e).await;
            }
        }
    });
    let body = Body::from_stream(futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx)));
    ([(header::CONTENT_TYPE, "application/x-ndjson")], body).into_response()
}

/// The ways `POST /v1/admin/import` can load an archive, listed by `/v1/admin/info` so a
/// client never asks an older server for a merge it would silently ignore.
pub const IMPORT_MODES: &[&str] = &["fresh", "merge"];

/// `?merge=true&dry_run=true`: a flag is `true`/`1` or `false`/`0`; anything else is an error.
fn import_flags(query: Option<&str>) -> Result<(bool, bool), String> {
    let (mut merge, mut dry_run) = (false, false);
    for pair in query.unwrap_or("").split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, "true"));
        let on = match v {
            "true" | "1" => true,
            "false" | "0" => false,
            _ => return Err(format!("{k}={v}: expected true or false")),
        };
        match k {
            "merge" => merge = on,
            "dry_run" => dry_run = on,
            _ => return Err(format!("unknown import parameter {k:?}")),
        }
    }
    if dry_run && !merge {
        return Err("dry_run=true previews a merge; pass merge=true with it".into());
    }
    Ok((merge, dry_run))
}

async fn import(
    State(state): State<AppState>,
    Extension(_): Extension<Owner>,
    req: Request,
) -> Response {
    let (merge, dry_run) = match import_flags(req.uri().query()) {
        Ok(f) => f,
        Err(e) => return ApiError::new(StatusCode::BAD_REQUEST, e).into_response(),
    };
    let stream = req.into_body().into_data_stream();
    let mut lines = LineReader::new(stream);
    let manifest = match lines.manifest().await {
        Ok(m) => m,
        Err(e) => return ApiError::new(StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    let schema = match state.store.archive_schema().await {
        Ok(s) => s,
        Err(e) => return ApiError::internal(e).into_response(),
    };
    if let Some(why) = manifest.incompatibility(&schema) {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "version_mismatch", "detail": why })),
        )
            .into_response();
    }
    let plan = ImportPlan {
        outbox_seq: manifest.outbox_seq,
        require_empty: true,
        merge: merge.then(|| MergeOptions {
            dry_run,
            now: state.clock.now(),
        }),
    };
    let mut source = ArchiveReader::new(lines, manifest);
    match state.store.archive_import(&plan, &mut source).await {
        Ok(ImportOutcome::Merged(report)) => {
            if !report.dry_run {
                eprintln!(
                    "axl: merged an archive from Axle {} ({} rows new, {} matched)",
                    source.manifest().axle_version,
                    report.imported.values().sum::<u64>(),
                    report.matched.values().sum::<u64>()
                );
            }
            // As for a fresh import, the counts were verified before COMMIT (or the
            // rollback, for a dry run): imported + added on the tables, imported + matched
            // against the manifest by the reader's end check and the client.
            Json(json!({
                "mode": "merge",
                "dry_run": report.dry_run,
                "imported": report.imported,
                "matched": report.matched,
                "added": report.added,
                "removed": report.removed,
                "manifest_counts": source.manifest().counts,
                "verified": "before_commit",
                "message_seq_offset": report.message_seq_offset,
                "setting_seq_offset": report.setting_seq_offset,
                "notes": report.notes,
                "notes_truncated": report.notes_truncated,
            }))
            .into_response()
        }
        Ok(ImportOutcome::Imported(counts)) => {
            eprintln!(
                "axl: imported an archive from Axle {} ({} rows)",
                source.manifest().axle_version,
                counts.values().sum::<u64>()
            );
            // `imported` was verified against the archive's manifest (by the reader) and against
            // the tables' row counts (by the store), both before COMMIT.
            Json(json!({
                "mode": "fresh",
                "imported": counts,
                "manifest_counts": source.manifest().counts,
                "verified": "before_commit",
            }))
            .into_response()
        }
        Ok(ImportOutcome::NotEmpty(blocking)) => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "not_empty",
                "detail": not_empty_text(&blocking),
                "blocking": blocking,
            })),
        )
            .into_response(),
        Err(StoreError::Archive(fault @ ArchiveFault::Conflict { .. })) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": "conflict", "detail": fault.to_string() })),
        )
            .into_response(),
        Err(StoreError::Archive(fault)) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid_archive", "detail": fault.to_string() })),
        )
            .into_response(),
        Err(e) => ApiError::internal(e).into_response(),
    }
}

/// `this server already holds 3 projects, 2 tasks; move needs a fresh server`.

#[derive(Deserialize)]
struct StartRequest {
    #[serde(default)]
    host: String,
    /// `move` (the default), `host-rename`, `backup`, `github` or `effects`.
    #[serde(default)]
    purpose: String,
}

async fn grant_start(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Json(req): Json<StartRequest>,
) -> Response {
    let ip = client_ip(
        &headers,
        &extensions,
        state.config.trusted_proxy_header.as_deref(),
    );
    if let Err(retry_after) = state
        .enroll_limit
        .check(state.store.as_ref(), &ip.to_string(), state.clock.now())
        .await
    {
        return super::rate_limited(retry_after);
    }
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    let url = match state.config.advertised_url(host) {
        Ok(url) => url,
        Err(e) => {
            return ApiError::new(StatusCode::SERVICE_UNAVAILABLE, e.to_string()).into_response();
        }
    };
    let start = match state
        .admin_grants
        .start_for(
            GrantPurpose::parse(&req.purpose),
            &req.host,
            Some(ip.to_string()),
            state.clock.now(),
        )
        .await
    {
        Ok(start) => start,
        Err(e) => return ApiError::internal(e).into_response(),
    };
    Json(json!({
        "device_code": start.device_code,
        "user_code": start.user_code,
        "verify_url": format!("{url}{GRANT_PATH}"),
        "interval": POLL_INTERVAL,
        "expires_in": start.expires_in,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct PollRequest {
    #[serde(default)]
    device_code: String,
}

async fn grant_poll(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Json(req): Json<PollRequest>,
) -> Response {
    let ip = client_ip(
        &headers,
        &extensions,
        state.config.trusted_proxy_header.as_deref(),
    );
    if let Err(retry_after) = state
        .enroll_limit
        .check(state.store.as_ref(), &ip.to_string(), state.clock.now())
        .await
    {
        return super::rate_limited(retry_after);
    }
    match state
        .admin_grants
        .poll(&req.device_code, state.clock.now())
        .await
    {
        Err(e) => ApiError::internal(e).into_response(),
        Ok(GrantPoll::Grant(grant)) => Json(json!({ "grant": grant })).into_response(),
        Ok(GrantPoll::Pending) => {
            ApiError::new(StatusCode::BAD_REQUEST, "authorization_pending").into_response()
        }
        Ok(GrantPoll::Denied) => ApiError::new(StatusCode::BAD_REQUEST, "denied").into_response(),
        Ok(GrantPoll::Expired) => ApiError::new(StatusCode::BAD_REQUEST, "expired").into_response(),
    }
}

#[derive(Deserialize)]
struct HostRenameRequest {
    /// The machine's agent token: which machine to rename.
    #[serde(default)]
    token: String,
    #[serde(default)]
    host: String,
    /// Release the reservation another machine's rename left on `host` first
    /// (`axl host rename --reclaim`). A name another machine uses is still refused.
    #[serde(default)]
    reclaim: bool,
}

/// Renames the machine whose token is `token` to `host`. 409 `host_taken` when another
/// machine uses the name (with `reclaim`, a rename's reservation is released first; active
/// use is still refused), 404 for a token that is not live, 400 for a name that cannot be one.
async fn host_rename(
    State(state): State<AppState>,
    Extension(_): Extension<Owner>,
    Json(req): Json<HostRenameRequest>,
) -> Response {
    use crate::service::hosts::HostError;
    let token = match state.auth.verify(req.token.trim(), state.clock.now()).await {
        Ok(Some(id)) => id,
        Ok(None) => {
            return ApiError::new(StatusCode::NOT_FOUND, "unknown or revoked machine token")
                .into_response();
        }
        Err(e) => return ApiError::internal(e).into_response(),
    };
    let renamed = if req.reclaim {
        state.hosts.rename_reclaiming(token, &req.host).await
    } else {
        state
            .hosts
            .rename(token, &req.host)
            .await
            .map(|(host, done)| (host, done, Default::default()))
    };
    match renamed {
        Ok((host, done, released)) => Json(json!({
            "host": host,
            "released": released.agents.len(),
            "released_to": released.renamed_to.join(", "),
            "agents": done.agents.iter().filter(|a| !a.shared).count(),
            "shared": done.agents.iter().filter(|a| a.shared).count(),
            "local_projects": done.local_projects,
        }))
        .into_response(),
        Err(HostError::Taken(why)) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": "host_taken", "detail": why })),
        )
            .into_response(),
        Err(HostError::Invalid(why)) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid_host", "detail": why })),
        )
            .into_response(),
        Err(HostError::Unreachable(why)) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": "reclaim_refused", "detail": why })),
        )
            .into_response(),
        Err(e) => ApiError::internal(e).into_response(),
    }
}
