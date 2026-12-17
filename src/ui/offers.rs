use super::{
    SessionCtx,
    components::{Nav, Shell},
    views::{UiError, UiResult, html},
};
use crate::{
    domain::{AgentId, Session},
    http::AppState,
    service::{identity::Resolved, sizing::SizingService},
};
use askama::Template;
use axum::{
    Extension,
    extract::{Query, State},
    response::Response,
};
use serde::Deserialize;

#[derive(Deserialize)]
pub struct OfferQuery {
    agent: String,
    #[serde(default)]
    show_all: bool,
}
struct OfferRow {
    id: String,
    title: String,
    size: &'static str,
    fit: String,
}
#[derive(Template)]
#[template(path = "offers.html")]
struct Page {
    shell: Shell,
    agent: String,
    rows: Vec<OfferRow>,
    hidden: usize,
    show_all: bool,
}

pub async fn page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(q): Query<OfferQuery>,
) -> UiResult<Response> {
    let agent_id: AgentId = q
        .agent
        .parse()
        .map_err(|_| UiError::NotFound("No such agent."))?;
    let agent = state
        .store
        .get_agent(agent_id)
        .await?
        .ok_or(UiError::NotFound("No such agent."))?;
    let project_id = agent
        .project_id
        .ok_or_else(|| UiError::Invalid("This agent has no project to claim from.".into()))?;
    let project = state
        .store
        .get_project(project_id)
        .await?
        .ok_or(UiError::NotFound("No such project."))?;
    let sessions = state.store.list_sessions(Some(project_id)).await?;
    let claimant: Session = sessions
        .into_iter()
        .filter(|(_, s)| s.agent_id == agent_id)
        .max_by_key(|(_, s)| s.last_heartbeat_at)
        .map(|(_, s)| s)
        .ok_or_else(|| {
            UiError::Invalid("This agent has no session to evaluate claim eligibility.".into())
        })?;
    let resolved = Resolved {
        project: Some(project),
        agent: agent.clone(),
        session: claimant,
    };
    let service = SizingService::new(state.store.clone(), state.clock.clone());
    let view = service
        .recommend(&resolved, project_id, usize::MAX, q.show_all)
        .await
        .map_err(|e| UiError::Invalid(e.to_string()))?;
    let rows = view
        .tasks
        .into_iter()
        .map(|item| OfferRow {
            id: item.task.id.to_string(),
            title: item.task.title,
            size: crate::service::sizing::size_str(item.task.size),
            fit: item.explanation.summary(),
        })
        .collect();
    html(&Page {
        shell: Shell::load(&state, &session, Nav::Board).await?,
        agent: agent_id.to_string(),
        rows,
        hidden: view.hidden_unknown,
        show_all: view.show_all,
    })
}
