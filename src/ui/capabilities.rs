use super::{
    SessionCtx,
    components::{Nav, Shell},
    views::{UiError, UiResult, html},
};
use crate::{
    domain::AgentId,
    http::AppState,
    service::{
        sizing::{ProfileEntryInput, SizingService},
        tasks::Caller,
    },
};
use askama::Template;
use axum::{
    Extension,
    extract::{Form, State},
    response::{IntoResponse, Redirect, Response},
};
use serde::Deserialize;

#[derive(Template)]
#[template(path = "capabilities.html")]
struct Page {
    shell: Shell,
    agent: Option<String>,
    profile: String,
    agents: Vec<(String, String)>,
}

#[derive(Deserialize)]
pub struct Query {
    agent: Option<String>,
}

pub async fn page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    axum::extract::Query(q): axum::extract::Query<Query>,
) -> UiResult<Response> {
    let Some(agent) = q.agent else {
        let agents = state
            .store
            .list_agents(u32::MAX)
            .await?
            .into_iter()
            .map(|a| {
                (
                    a.id.to_string(),
                    format!("{} · {} / {}", a.id, a.host, a.harness),
                )
            })
            .collect();
        return html(&Page {
            shell: Shell::load(&state, &session, Nav::Settings).await?,
            agent: None,
            profile: String::new(),
            agents,
        });
    };
    let id: AgentId = agent
        .parse()
        .map_err(|_| UiError::NotFound("No such agent."))?;
    let svc = SizingService::new(state.store.clone(), state.clock.clone());
    let profile = svc
        .profile(Caller::Human, id)
        .await
        .map_err(|e| UiError::Invalid(e.to_string()))?;
    let profile = profile
        .0
        .iter()
        .map(|(id, entry)| format!("{}={}", id.as_str(), entry.state.as_str()))
        .collect::<Vec<_>>()
        .join("\n");
    html(&Page {
        shell: Shell::load(&state, &session, Nav::Settings).await?,
        agent: Some(id.to_string()),
        profile,
        agents: Vec::new(),
    })
}

#[derive(Deserialize)]
pub struct ProfileForm {
    agent: String,
    profile: String,
}

pub async fn save(
    State(state): State<AppState>,
    Form(form): Form<ProfileForm>,
) -> UiResult<Response> {
    let id: AgentId = form
        .agent
        .parse()
        .map_err(|_| UiError::Invalid("Bad agent.".into()))?;
    let svc = SizingService::new(state.store.clone(), state.clock.clone());
    let current = svc
        .profile(Caller::Human, id)
        .await
        .map_err(|e| UiError::Invalid(e.to_string()))?;
    let mut entries = Vec::new();
    for line in form
        .profile
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        let (capability, state) = line.split_once('=').ok_or_else(|| {
            UiError::Invalid(
                "Use capability=capable, capability=incapable or capability=unknown, one per line."
                    .into(),
            )
        })?;
        let note = crate::store::CapabilityId::parse(capability.trim())
            .ok()
            .and_then(|capability| current.0.get(&capability))
            .and_then(|entry| entry.note.clone());
        entries.push(ProfileEntryInput {
            capability: capability.into(),
            state: state.into(),
            note,
        });
    }
    svc.set_profile(Caller::Human, id, &entries)
        .await
        .map_err(|e| UiError::Invalid(e.to_string()))?;
    Ok(Redirect::to(&format!("/ui/capabilities?agent={id}")).into_response())
}
