//! Forge webhooks and the App install callback, signature-authenticated (no bearer token):
//!
//! - `POST /v1/forge/{forge}/webhook[?hook=<hook id>]`: a forge event, verified with the
//!   App's webhook secret, or with the project's delivery-webhook secret when `hook` names
//!   it. Its hints become engine work in each scope that takes it.
//! - `GET /v1/forge/{forge}/install/callback?installation_id=&state=`: where the forge sends
//!   the browser after an App is installed; binds the installation to a scope.
//!
//! Only `github` is implemented; other forges answer `404`. Nothing here decides anything:
//! a delivery patches stored snapshots with what its payload states (`engine::patch`),
//! enqueues work for the rest (and refreshes installations).

use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::json;

use super::{ApiError, AppState};
use crate::delivery::engine::github::github_host;
use crate::delivery::engine::github::webhook::{
    DELIVERY_HEADER, EVENT_HEADER, SIGNATURE_HEADER, parse, verify_signature,
};
use crate::delivery::engine::hints::enqueue_hints;
use crate::delivery::engine::merge_queue::record_group;
use crate::delivery::engine::patch::{WebhookPatch, apply_facts};
use crate::delivery::engine::project::Projector;
use crate::delivery::engine::review::Codex;
use crate::delivery::engine::webhook::{Fact, WebhookDelivery, WebhookHint, WebhookKind};
use crate::delivery::github::resolver::{Binding, FORGE};
use crate::delivery::github::task_sources::GithubTaskSource;
use crate::delivery::links::RepoRef;
use crate::domain::{ProjectId, ScopeId};
use crate::service::forge_credentials::{ForgeCredentialService, InstallerProof, error_class};
use crate::service::task_sources::{
    SourceHint, TaskSourceAdapter, TaskSourceError, TaskSourceService,
};
use crate::store::{
    AccountStatus, QueuedWebhook, WEBHOOK_MAX_ATTEMPTS, WebhookEnqueue, WebhookOutcome,
    WebhookRecord, WebhookSettle,
};

/// The largest webhook body accepted (GitHub's push payloads stay well under it).
pub const FORGE_HOOK_BODY_MAX: usize = 2 * 1024 * 1024;
/// Webhook requests per minute per App or per hook, checked before the signature.
pub const FORGE_HOOK_PER_MINUTE: u32 = 600;
/// How long a delivery waits for an installation sync (GitHub gives up after 10 s).
pub const INSTALL_SYNC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

/// How a deployment that serves several scopes from one process hands a forge delivery to
/// them (call 1: the index is the embedder's). Without one, the receiving scope is the only
/// target. Each target applies its own binding check, dedupe, health record and enqueue.
#[async_trait]
pub trait ForgeScopes: Send + Sync {
    /// The scopes that may take a delivery from installation `external_id` on
    /// `(forge, host)`.
    async fn for_installation(&self, forge: &str, host: &str, external_id: &str) -> Vec<AppState>;
    /// The state of `scope`, for the install callback; `None` when it is not served here.
    async fn scope(&self, scope: ScopeId) -> Option<AppState>;
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/forge/{forge}/webhook", post(webhook))
        .route("/forge/{forge}/install/callback", get(install_callback))
}

#[derive(Debug, Default, Deserialize)]
pub struct HookQuery {
    hook: Option<String>,
}

fn bare(status: StatusCode) -> Response {
    status.into_response()
}

/// Which secret verified the delivery, and so what it may feed.
#[derive(Clone, Copy)]
enum Verified {
    /// The App's webhook secret: any scope that holds the installation.
    App,
    /// A project's delivery-webhook secret: only that project's repository, in this scope.
    Hook(ProjectId),
}

/// What one scope answers: an outcome it counted, or `Queued` (its worker counts it).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Answer {
    Counted(WebhookOutcome),
    Queued,
}

/// The best answer over the target scopes and the work they enqueued.
struct Applied {
    outcome: Answer,
    enqueued: usize,
}

impl Applied {
    fn counted(outcome: WebhookOutcome, enqueued: usize) -> Self {
        Self {
            outcome: Answer::Counted(outcome),
            enqueued,
        }
    }
}

fn rank(a: Answer) -> u8 {
    let Answer::Counted(o) = a else {
        return 4;
    };
    match o {
        WebhookOutcome::Accepted => 4,
        WebhookOutcome::Duplicate => 3,
        WebhookOutcome::Ignored => 2,
        WebhookOutcome::Unbound => 1,
        WebhookOutcome::BadSignature | WebhookOutcome::Parse => 0,
    }
}

/// `POST /v1/forge/{forge}/webhook`. In order: an unknown forge, or no secret for this route
/// (no App webhook secret; webhooks off or an unknown hook), is `404`; a body over 2 MiB
/// `413`; over 600 a minute `429`; a missing or bad signature `401` (no detail); a missing
/// event header or a body that does not parse `400`. Then each target scope takes it: a
/// delivery id the scope took already is `200 {"outcome":"duplicate"}`; an installation the
/// scope does not hold `202 unbound`, an event the engine ignores (`ping`) `202 ignored`.
/// Anything else with a delivery id is stored and answered `202 {"outcome":"queued"}` before
/// any GitHub call; the `webhook-deliveries` job does its work (`drain_webhook_deliveries`).
/// A delivery without an id is worked in the request: `202` with `accepted` (and how many
/// items it enqueued) or `ignored`.
pub async fn webhook(
    State(state): State<AppState>,
    Path(forge): Path<String>,
    Query(query): Query<HookQuery>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match webhook_inner(&state, &forge, query, &headers, body).await {
        Ok(r) | Err(r) => r,
    }
}

// Both arms are finished responses (the error arm is the early answer).
#[allow(clippy::result_large_err)]
async fn webhook_inner(
    state: &AppState,
    forge: &str,
    query: HookQuery,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, Response> {
    if forge != FORGE {
        return Err(bare(StatusCode::NOT_FOUND));
    }
    let host = github_host(&state.config.github.api_url);
    let internal = |e: &dyn std::fmt::Display| ApiError::internal(e).into_response();
    let (secret, verified, limit_key) = match query.hook.as_deref() {
        Some(hook) => {
            let (project, secret) = state
                .delivery
                .open_hook(hook)
                .await
                .map_err(|e| internal(&e))?
                .ok_or_else(|| bare(StatusCode::NOT_FOUND))?;
            (
                secret,
                Verified::Hook(project),
                format!("{forge}:hook:{hook}"),
            )
        }
        None => {
            let resolver = state
                .credentials
                .as_ref()
                .ok_or_else(|| bare(StatusCode::NOT_FOUND))?;
            let secret = resolver
                .webhook_secret()
                .await
                .map_err(|e| internal(&format!("webhook secret: {}", e.class())))?
                .ok_or_else(|| bare(StatusCode::NOT_FOUND))?;
            use secrecy::ExposeSecret;
            (
                secret.expose_secret().as_bytes().to_vec(),
                Verified::App,
                format!("{forge}:app"),
            )
        }
    };
    let bytes = axum::body::to_bytes(body, FORGE_HOOK_BODY_MAX)
        .await
        .map_err(|_| bare(StatusCode::PAYLOAD_TOO_LARGE))?;
    let now = state.clock.now();
    if let Err(retry) = state.forge_hook_limit.check(limit_key, now) {
        return Err(super::rate_limited(retry));
    }
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let host_ref = host.as_str();
    let record = |source: String, event: Option<String>, outcome| {
        state.webhook_health.record(&WebhookRecord {
            forge,
            host: host_ref,
            source: &source,
            event: event.as_deref(),
            outcome,
            now,
        });
    };
    if !verify_signature(&secret, &bytes, header(SIGNATURE_HEADER)) {
        record(String::new(), None, WebhookOutcome::BadSignature);
        return Err(bare(StatusCode::UNAUTHORIZED));
    }
    let hook_source = |p: ProjectId| format!("hook:{p}");
    let event = header(EVENT_HEADER).unwrap_or_default();
    let delivery = match parse(event, &bytes, &host) {
        Ok(d) => d,
        Err(e) => {
            let source = match verified {
                Verified::Hook(p) => hook_source(p),
                Verified::App => String::new(),
            };
            record(source, None, WebhookOutcome::Parse);
            return Err(ApiError::new(StatusCode::BAD_REQUEST, e.to_string()).into_response());
        }
    };
    let delivery_id = header(DELIVERY_HEADER)
        .map(str::trim)
        .filter(|d| !d.is_empty() && d.len() <= 200)
        .map(str::to_string);
    let source = source_of(verified, &delivery);
    let raw = Raw {
        event,
        body: &bytes,
        hook_project: match verified {
            Verified::Hook(p) => Some(p),
            Verified::App => None,
        },
    };
    let targets: Vec<AppState> = match (verified, &state.forge_scopes, &delivery.installation) {
        (Verified::App, Some(scopes), Some(inst)) => {
            scopes.for_installation(forge, &host, inst).await
        }
        _ => vec![state.clone()],
    };
    let mut best: Option<Applied> = None;
    for target in &targets {
        // Another scope's buffer: no job of this server flushes it, so this state does.
        // shortcut: an embedder building a fresh AppState per call grows this list; prune
        // entries with Arc::strong_count == 1 and an empty buffer if that turns up.
        if !Arc::ptr_eq(&target.webhook_health, &state.webhook_health) {
            let mut known = state
                .forge_health_targets
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !known
                .iter()
                .any(|(b, _)| Arc::ptr_eq(b, &target.webhook_health))
            {
                known.push((target.webhook_health.clone(), target.store.clone()));
            }
        }
        let a = apply_in_scope(
            target,
            &delivery,
            verified,
            &source,
            delivery_id.as_deref(),
            &host,
            &raw,
        )
        .await
        .map_err(|e| internal(&e))?;
        best = Some(match best {
            Some(b) if rank(b.outcome) >= rank(a.outcome) => Applied {
                outcome: b.outcome,
                enqueued: b.enqueued + a.enqueued,
            },
            Some(b) => Applied {
                outcome: a.outcome,
                enqueued: a.enqueued + b.enqueued,
            },
            None => a,
        });
    }
    let applied = match best {
        Some(a) => a,
        None => {
            // No scope holds the installation: dropped, and counted here.
            record(
                source,
                Some(delivery.event.clone()),
                WebhookOutcome::Unbound,
            );
            Applied::counted(WebhookOutcome::Unbound, 0)
        }
    };
    Ok(match applied.outcome {
        Answer::Queued => (StatusCode::ACCEPTED, Json(json!({ "outcome": "queued" }))),
        Answer::Counted(o) => (
            if o == WebhookOutcome::Duplicate {
                StatusCode::OK
            } else {
                StatusCode::ACCEPTED
            },
            Json(json!({ "outcome": o.as_str(), "enqueued": applied.enqueued })),
        ),
    }
    .into_response())
}

/// The health source of a verified delivery: `hook:<project>`, its installation, or `app`.
fn source_of(verified: Verified, delivery: &WebhookDelivery) -> String {
    match verified {
        Verified::Hook(p) => format!("hook:{p}"),
        Verified::App => delivery
            .installation
            .clone()
            .unwrap_or_else(|| "app".to_string()),
    }
}

/// The verified request, as a queued delivery stores it.
struct Raw<'a> {
    event: &'a str,
    body: &'a [u8],
    hook_project: Option<ProjectId>,
}

/// Whether `state`'s scope holds `installation` (call 4): always under `Binding::Auto`;
/// under `SignedState` only when a `forge_accounts` row names it and is not removed.
async fn bound(
    state: &AppState,
    installation: Option<&str>,
    host: &str,
) -> Result<bool, crate::store::StoreError> {
    let Some(resolver) = &state.credentials else {
        return Ok(false);
    };
    if resolver.binding() == Binding::Auto {
        return Ok(true);
    }
    let Some(inst) = installation else {
        return Ok(false);
    };
    Ok(state
        .store
        .list_forge_accounts(FORGE, host)
        .await?
        .iter()
        .any(|a| a.external_id == inst && a.status != AccountStatus::Removed))
}

/// One scope's handling of a verified delivery: binding (App deliveries), dedupe, then the
/// queue (or, without a delivery id, the work itself); every outcome but `queued` is counted
/// in this scope's health here.
async fn apply_in_scope(
    t: &AppState,
    delivery: &WebhookDelivery,
    verified: Verified,
    source: &str,
    delivery_id: Option<&str>,
    host: &str,
    raw: &Raw<'_>,
) -> Result<Applied, ForgeApplyError> {
    let now = t.clock.now();
    let record = |outcome| {
        t.webhook_health.record(&WebhookRecord {
            forge: FORGE,
            host,
            source,
            event: Some(&delivery.event),
            outcome,
            now,
        });
    };
    let concerns_engine = !matches!(delivery.kind, WebhookKind::Ignored);
    if matches!(verified, Verified::App)
        && concerns_engine
        && !bound(t, delivery.installation.as_deref(), host).await?
    {
        record(WebhookOutcome::Unbound);
        return Ok(Applied::counted(WebhookOutcome::Unbound, 0));
    }
    let outcome = match delivery_id {
        Some(id) if concerns_engine => {
            let queued = t
                .store
                .enqueue_webhook_delivery(&WebhookEnqueue {
                    forge: FORGE,
                    host,
                    delivery_id: id,
                    event: raw.event,
                    body: raw.body,
                    hook_project: raw.hook_project,
                    now,
                })
                .await?;
            if !queued {
                record(WebhookOutcome::Duplicate);
                return Ok(Applied::counted(WebhookOutcome::Duplicate, 0));
            }
            t.webhook_wake.notify_one();
            return Ok(Applied {
                outcome: Answer::Queued,
                enqueued: 0,
            });
        }
        // Nothing to do but dedupe: claimed and finished at once.
        Some(id) => {
            if !t.store.claim_webhook_delivery(FORGE, host, id, now).await? {
                (WebhookOutcome::Duplicate, 0)
            } else {
                t.store
                    .finish_webhook_delivery(FORGE, host, id, now)
                    .await?;
                (WebhookOutcome::Ignored, 0)
            }
        }
        // No id to queue it under: worked here.
        None => work(t, delivery, verified, None, host, now).await?,
    };
    record(outcome.0);
    Ok(Applied::counted(outcome.0, outcome.1))
}

/// A verified delivery's work, in the request (no delivery id) or in the
/// `webhook-deliveries` job: the payload's facts patched onto stored snapshots, engine work
/// and task-source imports enqueued, config syncs queued, and the engine nudged. Returns
/// the outcome to count and how many items it enqueued. `received_at` orders its patches.
async fn work(
    t: &AppState,
    delivery: &WebhookDelivery,
    verified: Verified,
    delivery_id: Option<&str>,
    host: &str,
    received_at: time::OffsetDateTime,
) -> Result<(WebhookOutcome, usize), ForgeApplyError> {
    let now = t.clock.now();
    Ok('work: {
        match &delivery.kind {
            WebhookKind::Ignored => (WebhookOutcome::Ignored, 0),
            WebhookKind::Installations => {
                sync_installations(t).await;
                reconcile_repos(t, delivery.installation.clone());
                (WebhookOutcome::Accepted, 0)
            }
            WebhookKind::Hints { repo, hints } => {
                if let Verified::Hook(project) = verified {
                    let own = t
                        .store
                        .get_project_delivery(project)
                        .await?
                        .and_then(|d| d.repo)
                        .and_then(|r| RepoRef::parse(&r))
                        .is_some_and(|r| r.to_string().eq_ignore_ascii_case(&repo.path));
                    if !own {
                        break 'work (WebhookOutcome::Ignored, 0);
                    }
                }
                let detail = match delivery_id {
                    Some(id) => format!("{} delivery {id}", delivery.event),
                    None => delivery.event.clone(),
                };
                // What the payload states is patched onto the stored snapshots first; a PR
                // it settles needs no read, so its hint is dropped.
                let projector =
                    Projector::new(t.delivery.clone(), Arc::new(Codex)).with_events(t.bus.clone());
                let patched = apply_facts(
                    &*t.store,
                    Some(&projector),
                    &WebhookPatch {
                        repo,
                        event: &delivery.event,
                        delivery: delivery_id,
                        received_at,
                    },
                    &delivery.facts,
                )
                .await?;
                for fact in &delivery.facts {
                    if let Fact::Group(g) = fact {
                        record_group(&*t.store, &repo.path, g, received_at).await?;
                    }
                    if let Fact::Push(push) = fact {
                        crate::service::delivery::followup::pause_after_external_user_push(
                            &*t.store,
                            repo,
                            push,
                            received_at,
                            now,
                        )
                        .await?;
                    }
                }
                let hints: Vec<WebhookHint> = hints
                    .iter()
                    .filter(|h| !matches!(h, WebhookHint::Pr(n) if patched.settled.contains(n)))
                    .cloned()
                    .collect();
                let r = enqueue_hints(&*t.store, repo, &hints, Some(&detail), now).await?;
                let mut source_count = if let Some(client) = &t.merger {
                    let source = GithubTaskSource::new(
                        t.store.clone(),
                        client.clone(),
                        Arc::new(TaskSourceService::new(t.store.clone(), t.tasks.clone())),
                        t.clock.clone(),
                        host,
                    );
                    let mut imported = 0;
                    for hint in &hints {
                        let source_hint = match hint {
                            WebhookHint::Issue(number) => Some(SourceHint {
                                host: host.to_string(),
                                repository: repo.path.clone(),
                                item_id: number.to_string(),
                                binding_id: None,
                            }),
                            WebhookHint::ProjectItem {
                                project_node_id,
                                issue_number,
                                ..
                            } => Some(SourceHint {
                                host: host.to_string(),
                                repository: repo.path.clone(),
                                item_id: issue_number.to_string(),
                                binding_id: Some(project_node_id.clone()),
                            }),
                            _ => None,
                        };
                        if let Some(source_hint) = source_hint {
                            imported += source
                                .observe(source_hint)
                                .await
                                .map_err(ForgeApplyError::Source)?;
                        }
                    }
                    imported
                } else {
                    0
                };
                // Event triggers need only the read credential; task-source lifecycle writes
                // above retain their existing merger requirement.
                if let (Some(client), Some(r)) = (&t.review_client, RepoRef::parse(&repo.path)) {
                    source_count += crate::delivery::github::event_rules::GithubEventRules::new(
                        t.store.clone(),
                        client.clone(),
                        t.tasks.clone(),
                        t.messages.clone(),
                        t.clock.clone(),
                    )
                    .observe(&r, &hints)
                    .await
                    .map_err(ForgeApplyError::Source)?;
                }
                // A push to the bound config repo's branch queues its sync (the binding row
                // is the queue; the workers' config sync reads it), and a push to a project
                // repo's default branch its `.axle/config.toml` sync.
                let mut config_queued = false;
                if delivery.event == "push"
                    && let Some(branch) = hints.iter().find_map(|h| match h {
                        WebhookHint::Branch(b) => Some(b),
                        _ => None,
                    })
                    && let Some(after) = hints.iter().find_map(|h| match h {
                        WebhookHint::Head(c) => Some(c),
                        _ => None,
                    })
                {
                    config_queued = t
                        .store
                        .queue_config_sync(&repo.path, branch, after, now)
                        .await?;
                    // A push to the default branch queues the repo's projects' file syncs.
                    if delivery.default_branch.as_deref() == Some(branch.as_str()) {
                        config_queued |= crate::service::config_sync::queue_project_pushes(
                            &*t.store, &repo.path, after, now,
                        )
                        .await?;
                    }
                }
                if !r.tracked && patched.patched == 0 && source_count == 0 && !config_queued {
                    break 'work (WebhookOutcome::Ignored, 0);
                }
                t.bus
                    .emit(crate::events::Event::EngineNudge {
                        repo: repo.path.clone(),
                    })
                    .await;
                (WebhookOutcome::Accepted, r.enqueued + source_count)
            }
        }
    })
}

/// Queued deliveries worked at once, and claimed at once: a claimed row is always running,
/// never waiting out its lease behind the others in a batch.
pub const DRAIN_PARALLEL: usize = 4;
/// How often a worker renews the lease of the delivery it is working (a quarter of
/// `WEBHOOK_LEASE`), so a slow one is not taken over and run twice by another replica.
pub const WEBHOOK_RENEW_EVERY: std::time::Duration = std::time::Duration::from_secs(30);
/// How often the `webhook-deliveries` job looks for queued deliveries without a wake.
pub const WEBHOOK_DRAIN_POLL: std::time::Duration = std::time::Duration::from_secs(2);

/// Works every queued delivery of `t`'s scope that is due (the `webhook-deliveries` job's
/// pass, and what tests call): claims `DRAIN_PARALLEL` at a time and works them at once,
/// and settles each (done, retried after `EffectsService::backoff`, or dead after
/// `WEBHOOK_MAX_ATTEMPTS`). Returns how many it claimed.
pub async fn drain_webhook_deliveries(t: &AppState) -> Result<usize, crate::store::StoreError> {
    use futures_util::StreamExt;
    let mut claimed = 0;
    loop {
        let batch = t
            .store
            .claim_webhook_deliveries(t.clock.now(), DRAIN_PARALLEL as u32)
            .await?;
        if batch.is_empty() {
            return Ok(claimed);
        }
        claimed += batch.len();
        futures_util::stream::iter(batch)
            .for_each_concurrent(DRAIN_PARALLEL, |item| work_queued(t, item))
            .await;
    }
}

/// The longest `last_error` kept.
const LAST_ERROR_MAX: usize = 500;

/// Works one claimed delivery and settles it, renewing its lease every
/// `Timing::webhook_renew_every` meanwhile. A lost lease (the renew finds it no longer this
/// claim's) stops the work unsettled: the new holder owns it. Health and the metric are
/// recorded only when the settle lands: a refused one means another worker holds it now.
async fn work_queued(t: &AppState, item: QueuedWebhook) {
    let parsed = parse(&item.event, &item.body, &item.host);
    let run = async {
        match &parsed {
            Ok(delivery) => {
                let verified = item.hook_project.map_or(Verified::App, Verified::Hook);
                work(
                    t,
                    delivery,
                    verified,
                    Some(&item.delivery_id),
                    &item.host,
                    item.received_at,
                )
                .await
                .map(|(o, _)| (o, source_of(verified, delivery)))
                .map_err(|e| e.to_string())
            }
            Err(e) => Err(format!("parse: {e}")),
        }
    };
    // Each beat is one short statement on a pooled connection; none is held across `run`.
    let lease = async {
        loop {
            tokio::time::sleep(t.timing.webhook_renew_every).await;
            match t
                .store
                .renew_webhook_delivery(
                    &item.forge,
                    &item.host,
                    &item.delivery_id,
                    item.attempts,
                    t.clock.now(),
                )
                .await
            {
                Ok(true) => {}
                Ok(false) => return,
                // A blip: the next beat, or the settle's fence, finds out whether it held.
                Err(e) => eprintln!(
                    "axl: forge webhook: renewing delivery {}: {e}",
                    item.delivery_id
                ),
            }
        }
    };
    let result = tokio::select! {
        r = run => r,
        () = lease => {
            eprintln!(
                "axl: forge webhook: delivery {} (attempt {}): lease lost, stopped",
                item.delivery_id, item.attempts
            );
            return;
        }
    };
    let now = t.clock.now();
    let settle = match &result {
        Ok(_) => WebhookSettle::Done,
        Err(e) => {
            let error: String = e.chars().take(LAST_ERROR_MAX).collect();
            // A stored body that no longer parses never will.
            if parsed.is_err() || item.attempts >= WEBHOOK_MAX_ATTEMPTS {
                WebhookSettle::Dead { error }
            } else {
                WebhookSettle::Retry {
                    at: now + crate::service::effects::EffectsService::backoff(item.attempts),
                    error,
                }
            }
        }
    };
    let label = match settle {
        WebhookSettle::Done => "done",
        WebhookSettle::Retry { .. } => "retry",
        WebhookSettle::Dead { .. } => "dead",
    };
    match t
        .store
        .settle_webhook_delivery(
            &item.forge,
            &item.host,
            &item.delivery_id,
            item.attempts,
            &settle,
            now,
        )
        .await
    {
        Ok(true) => {
            let took = std::time::Duration::try_from(now - item.received_at).unwrap_or_default();
            t.metrics.webhook_process_seconds(label, took);
            if let (Ok((outcome, source)), Ok(delivery)) = (&result, &parsed) {
                t.webhook_health.record(&WebhookRecord {
                    forge: &item.forge,
                    host: &item.host,
                    source,
                    event: Some(&delivery.event),
                    outcome: *outcome,
                    now: item.received_at,
                });
            }
            if let Err(e) = &result {
                eprintln!(
                    "axl: forge webhook: delivery {} ({label}, attempt {}): {e}",
                    item.delivery_id, item.attempts
                );
            }
        }
        Ok(false) => {}
        Err(e) => eprintln!(
            "axl: forge webhook: settle delivery {}: {e}",
            item.delivery_id
        ),
    }
}

#[derive(Debug, thiserror::Error)]
enum ForgeApplyError {
    #[error(transparent)]
    Store(#[from] crate::store::StoreError),
    #[error(transparent)]
    Source(#[from] TaskSourceError),
}

/// Refreshes this scope's installations, at most `INSTALL_SYNC_TIMEOUT`; a failure is
/// logged (the hourly refresh tries again).
async fn sync_installations(t: &AppState) {
    let Some(resolver) = t.credentials.clone() else {
        return;
    };
    let service = ForgeCredentialService::new(t.store.clone(), t.clock.clone(), resolver);
    match tokio::time::timeout(INSTALL_SYNC_TIMEOUT, service.sync_installations()).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => eprintln!("axl: GitHub App: sync: {}: {e}", error_class(&e)),
        Err(_) => eprintln!("axl: GitHub App: sync: timed out; retrying hourly"),
    }
}

/// Re-lists the repositories of the installation a delivery names (the payload is only a
/// hint) and records them as projects, in the background, at most `REPO_SYNC_TIMEOUT`; a
/// failure is logged (the leader's hourly refresh tries again).
fn reconcile_repos(t: &AppState, installation: Option<String>) {
    let (Some(resolver), Some(installation)) = (t.credentials.clone(), installation) else {
        return;
    };
    let service = crate::service::forge_projects::ForgeProjectService::new(
        t.store.clone(),
        t.clock.clone(),
        resolver,
    )
    .with_events(t.bus.clone());
    tokio::spawn(async move {
        match tokio::time::timeout(
            REPO_SYNC_TIMEOUT,
            service.reconcile_installation(&installation),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => eprintln!("axl: GitHub App: repositories: {}", error_class(&e)),
            Err(_) => eprintln!("axl: GitHub App: repositories: timed out; retrying hourly"),
        }
    });
}

/// How long a webhook-triggered repository listing may run.
const REPO_SYNC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

#[derive(Debug, Default, Deserialize)]
pub struct CallbackQuery {
    installation_id: Option<String>,
    state: Option<String>,
    /// The OAuth code GitHub adds when the App requests user authorization during install
    /// (`request_oauth_on_install`). Never logged or echoed.
    code: Option<String>,
}

fn text(status: StatusCode, body: &str) -> Response {
    (
        status,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )],
        format!("{body}\n"),
    )
        .into_response()
}

/// `GET /v1/forge/{forge}/install/callback`: the App's setup URL. Under `Binding::Auto`
/// (one scope) it syncs the App's installations; a `state` that is present must still
/// verify. No proof of who installed is needed there: every installation of the App belongs
/// to the one scope anyway, so a substituted id gains nothing.
///
/// Under `SignedState` (several scopes share one App) the `state` must verify and name a
/// scope served here, and the OAuth `code` GitHub sends with it must prove that the user who
/// completed the install can access `installation_id` (`GET /user/installations` with the
/// user-to-server token the code buys). Without that, anyone holding a valid install link
/// for their own scope could bind another tenant's installation id. A missing or refused
/// code, an id the user cannot access, or an App without an OAuth client is `403`. Answers a
/// short text page.
pub async fn install_callback(
    State(state): State<AppState>,
    Path(forge): Path<String>,
    Query(q): Query<CallbackQuery>,
) -> Response {
    if forge != FORGE {
        return bare(StatusCode::NOT_FOUND);
    }
    let Some(resolver) = state.credentials.clone() else {
        return bare(StatusCode::NOT_FOUND);
    };
    let Some(installation) = q
        .installation_id
        .as_deref()
        .and_then(|i| i.trim().parse::<i64>().ok())
        .filter(|i| *i > 0)
    else {
        return text(
            StatusCode::BAD_REQUEST,
            "The installation id is missing or not a number.",
        );
    };
    let now = state.clock.now();
    let signed = q.state.as_deref().filter(|s| !s.trim().is_empty());
    let scope = match (resolver.secret_key(), signed) {
        (Some(key), Some(s)) => match crate::delivery::install_state::verify(key, s, now) {
            Ok(scope) => Some(scope),
            Err(e) => {
                return text(
                    StatusCode::BAD_REQUEST,
                    &format!(
                        "This install link cannot be used: {e}. Start the install again from Axle."
                    ),
                );
            }
        },
        (None, Some(_)) if resolver.binding() == Binding::SignedState => {
            return bare(StatusCode::NOT_FOUND);
        }
        _ => None,
    };
    if resolver.binding() == Binding::Auto {
        let service =
            ForgeCredentialService::new(state.store.clone(), state.clock.clone(), resolver);
        return match service.sync_installations().await {
            Ok(_) => text(
                StatusCode::OK,
                &format!(
                    "GitHub App installation {installation} is connected to this Axle server. You can close this tab."
                ),
            ),
            Err(e) => {
                eprintln!("axl: GitHub App: sync: {}: {e}", error_class(&e));
                text(
                    StatusCode::BAD_GATEWAY,
                    &format!(
                        "Axle could not read the App's installations ({}). Try again in a minute.",
                        error_class(&e)
                    ),
                )
            }
        };
    }
    let Some(scope) = scope else {
        if resolver.secret_key().is_none() {
            return bare(StatusCode::NOT_FOUND);
        }
        return text(
            StatusCode::BAD_REQUEST,
            "This install link has no signed state. Start the install again from Axle.",
        );
    };
    let target = match (&state.forge_scopes, state.scope_id) {
        (Some(scopes), _) => scopes.scope(scope).await,
        (None, Some(own)) if own == scope => Some(state.clone()),
        _ => None,
    };
    let Some(target) = target else {
        return text(
            StatusCode::BAD_REQUEST,
            "The install link names a workspace this server does not serve.",
        );
    };
    let Some(target_resolver) = target.credentials.clone() else {
        return bare(StatusCode::NOT_FOUND);
    };
    let service =
        ForgeCredentialService::new(target.store.clone(), target.clock.clone(), target_resolver);
    let Some(code) = q.code.as_deref().map(str::trim).filter(|c| !c.is_empty()) else {
        return text(
            StatusCode::FORBIDDEN,
            "GitHub sent no authorization with this install, so Axle cannot confirm who \
             installed it. The App must request user authorization during installation; start \
             the install again from Axle.",
        );
    };
    match service.confirm_installer(code, installation).await {
        Ok(InstallerProof::Confirmed) => {}
        Ok(InstallerProof::NotListed) => {
            return text(
                StatusCode::FORBIDDEN,
                &format!(
                    "The GitHub account that authorized this install cannot access installation \
                     {installation}, so it was not connected."
                ),
            );
        }
        Ok(InstallerProof::BadCode) => {
            return text(
                StatusCode::FORBIDDEN,
                "GitHub did not accept the authorization from this install (it may have expired \
                 or been used). Start the install again from Axle.",
            );
        }
        Ok(InstallerProof::NoOAuthClient) => {
            return text(
                StatusCode::FORBIDDEN,
                "This server has no OAuth client ID and secret for the GitHub App, so it cannot \
                 confirm who installed it. Set AXL_GITHUB_APP_CLIENT_ID and \
                 AXL_GITHUB_APP_CLIENT_SECRET, or store the App with them.",
            );
        }
        Err(e) => {
            eprintln!("axl: GitHub App: confirm install: {}: {e}", error_class(&e));
            return text(
                StatusCode::BAD_GATEWAY,
                &format!(
                    "Axle could not confirm the install with GitHub ({}). Try again in a minute.",
                    error_class(&e)
                ),
            );
        }
    }
    match service.bind_installation(installation).await {
        Ok(a) => text(
            StatusCode::OK,
            &format!(
                "GitHub App installation {} ({}) is connected. You can close this tab.",
                a.external_id, a.account_login
            ),
        ),
        Err(e) => {
            eprintln!("axl: GitHub App: bind: {}: {e}", error_class(&e));
            text(
                StatusCode::BAD_GATEWAY,
                &format!(
                    "Axle could not bind installation {installation} ({}).",
                    error_class(&e)
                ),
            )
        }
    }
}
