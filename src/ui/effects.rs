//! Scope-local view and operator retry action for failed durable effects.
use askama::Template;
use axum::Extension;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Redirect, Response};
use time::OffsetDateTime;
use uuid::Uuid;

use super::SessionCtx;
use super::components::{Nav, Shell};
use super::views::{UiError, UiResult, html};
use crate::http::AppState;
use crate::service::effects::EffectsService;
use crate::store::{ExtensionAuditWrite, QueuedEffect};

#[derive(Template)]
#[template(path = "effects.html")]
struct EffectsPage {
    shell: Shell,
    rows: Vec<EffectRow>,
    now: OffsetDateTime,
    tabs: &'static [(&'static str, &'static str, &'static str)],
}

struct EffectRow {
    id: String,
    kind: String,
    key: String,
    state: String,
    dead: bool,
    attempts: i64,
    max_attempts: i64,
    next: String,
    error: String,
    retryable: bool,
    /// Why a dead row cannot be retried (`store::retry_refusal`).
    refusal: Option<&'static str>,
}

impl From<QueuedEffect> for EffectRow {
    fn from(effect: QueuedEffect) -> Self {
        let dead = effect.state == "dead";
        let refusal = crate::store::retry_refusal(&effect.kind, &effect.effect_key);
        Self {
            id: effect.id.to_string(),
            kind: effect.kind,
            key: effect.effect_key,
            state: effect.state.clone(),
            dead,
            attempts: effect.attempts,
            max_attempts: effect.max_attempts,
            next: effect.next_attempt_at.to_string(),
            error: effect.last_error_class.unwrap_or_else(|| "—".into()),
            retryable: dead && refusal.is_none(),
            refusal,
        }
    }
}

pub async fn page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
) -> UiResult<Response> {
    let now = state.clock.now();
    let rows = EffectsService::new(state.store.clone())
        .list_stuck(now, 100)
        .await?
        .into_iter()
        .map(EffectRow::from)
        .collect();
    let page = EffectsPage {
        shell: Shell::load(&state, &session, Nav::Engine).await?,
        rows,
        now,
        tabs: super::engine::ENGINE_TABS,
    };
    Ok(html(&page)?.into_response())
}

pub async fn retry_dead(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Path(id): Path<String>,
) -> UiResult<Response> {
    let id = Uuid::parse_str(&id).map_err(|_| UiError::NotFound("No such effect."))?;
    let now = state.clock.now();
    if !state
        .store
        .retry_dead_effect_audited(
            id,
            now,
            &ExtensionAuditWrite {
                id: Uuid::now_v7(),
                project_id: session.scope.map(|project| project.as_uuid()),
                registry_id: None,
                extension_name: None,
                action: "effect_retry".into(),
                outcome: Some("requeued".into()),
                actor: Some("owner".into()),
                created_at: now,
            },
        )
        .await?
    {
        return Err(UiError::Conflict(
            "This effect is no longer dead, or its kind cannot be retried.".into(),
        ));
    }
    Ok(Redirect::to("/ui/effects").into_response())
}
