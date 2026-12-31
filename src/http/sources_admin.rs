//! The owner's agent context source routes, for `axl sources` (`docs/sources.md`). They sit
//! behind `admin::require_github_owner`, beside the registry routes: a source is a GitHub
//! repository the server reads.
//!
//! - `GET /v1/admin/sources`: the subscribed sources, then the config files' read-only ones
//!   (`from` names the file);
//! - `POST /v1/admin/sources` `{"repo": "owner/repo[@ref][:path]", "mode": "auto",
//!   "applies_to": "all" | ["<project key>", …], "replace": false}`: subscribe, or move and
//!   widen a subscribed one; with `"replace": true`, `applies_to` replaces where it applies
//!   (narrowing to a list also turns `auto_install` off);
//! - `POST /v1/admin/sources/refresh|remove` `{"repo": "owner/repo"}`;
//! - `POST /v1/admin/sources/validate` `{"repo": "owner/repo[@ref][:path]"}`: read the layout
//!   at the resolved commit and save nothing;
//! - `POST /v1/admin/sources/disable|enable` `{"project": "<key>", "repo": "owner/repo",
//!   "skill": "<name>"}`: turn a source (or, with `skill`, one skill) off or back on for one
//!   project, as its Agent context page does.

use std::collections::HashMap;

use axum::extract::{DefaultBodyLimit, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use super::AppState;
use crate::service::sources::{self, Checked, Mode};
use crate::store::{AgentSource, StoreError};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/sources", get(list).post(add))
        .route("/admin/sources/refresh", post(refresh))
        .route("/admin/sources/remove", post(remove))
        .route("/admin/sources/validate", post(validate))
        .route("/admin/sources/disable", post(disable))
        .route("/admin/sources/enable", post(enable))
        .layer(DefaultBodyLimit::max(16 * 1024))
}

#[derive(Deserialize)]
struct RepoBody {
    repo: String,
}

#[derive(Deserialize)]
struct SwitchBody {
    project: String,
    repo: String,
    skill: Option<String>,
}

#[derive(Deserialize)]
struct AddBody {
    repo: String,
    #[serde(default = "auto_mode")]
    mode: Mode,
    applies_to: Value,
    /// Replace `applies_to` instead of widening it (`axl sources add --replace`).
    #[serde(default)]
    replace: bool,
}

fn auto_mode() -> Mode {
    Mode::Auto
}

fn error(e: StoreError) -> Response {
    let (status, class) = match &e {
        StoreError::Invalid(_) => (StatusCode::UNPROCESSABLE_ENTITY, "invalid"),
        StoreError::NotFound(_) => (StatusCode::NOT_FOUND, "not_found"),
        // A refresh raced another change to the source (`updates::refresh_update`).
        StoreError::Conflict(_) => (StatusCode::CONFLICT, "conflict"),
        _ => return super::ApiError::internal(e).into_response(),
    };
    (
        status,
        Json(json!({ "error": class, "detail": e.to_string() })),
    )
        .into_response()
}

/// Project id → key, to show and accept keys while the store keeps ids.
async fn project_keys(state: &AppState) -> Result<HashMap<String, String>, StoreError> {
    Ok(state
        .store
        .list_projects()
        .await?
        .into_iter()
        .map(|p| (p.id.to_string(), p.key))
        .collect())
}

fn source_json(s: &AgentSource, keys: &HashMap<String, String>) -> Value {
    let applies_to = match s.applies_to.as_array() {
        Some(ids) => Value::Array(
            ids.iter()
                .filter_map(Value::as_str)
                .map(|id| Value::String(keys.get(id).cloned().unwrap_or_else(|| id.into())))
                .collect(),
        ),
        None => s.applies_to.clone(),
    };
    json!({
        "id": s.id,
        "repo": s.repo,
        "path": s.path,
        "ref": s.reference,
        "revision": s.revision,
        "policy": s.policy,
        "mode": s.mode,
        "applies_to": applies_to,
        "live_commit": s.live_commit,
        "seen_commit": s.seen_commit,
        "license": s.license,
        "behind_by": s.behind_by,
        "behind_of": s.behind_of,
        // The config file a read-only row comes from (`skills::file_sources` gives it the nil
        // id); `null` for a source added with the CLI or on the page.
        "from": if s.id.is_nil() { s.origin.clone() } else { None },
        // Set on a read-only row by `list` (`shadowed_in`); always `null` on a stored one.
        "shadowed_in": null,
    })
}

/// What was read at the commit: skill names (not their text), dropped parts and external repos.
fn checked_json(c: &Checked) -> Value {
    let skills: Vec<Value> = c
        .contents
        .contents
        .skills
        .iter()
        .map(|s| json!({ "name": s.name, "description": s.description, "path": s.path, "always": s.always }))
        .collect();
    json!({
        "repo": c.repo,
        "path": c.path,
        "ref": c.reference,
        "commit": c.commit,
        "skills": skills,
        "dropped": c.contents.contents.dropped,
        "external": c.contents.external,
        "requires_install_approval": c.contents.contents.requires_install_approval,
        "newer_commit": c.newer_commit,
        "update": c.update,
    })
}

async fn with_check(state: &AppState, r: Result<(AgentSource, Checked), StoreError>) -> Response {
    let keys = match project_keys(state).await {
        Ok(k) => k,
        Err(e) => return error(e),
    };
    match r {
        Ok((source, checked)) => {
            let mut v = source_json(&source, &keys);
            v["check"] = checked_json(&checked);
            // A saved source asks for an install only as its mode decides (`save_checked`).
            v["check"]["requires_install_approval"] =
                crate::service::sources::wants_install(&source.mode, &checked.contents).into();
            Json(v).into_response()
        }
        Err(e) => error(e),
    }
}

async fn list(State(state): State<AppState>) -> Response {
    let r = async {
        let projects = state.store.list_projects().await?;
        let keys = projects
            .iter()
            .map(|p| (p.id.to_string(), p.key.clone()))
            .collect();
        let stored = state.store.list_sources().await?;
        let mut list: Vec<Value> = stored.iter().map(|s| source_json(s, &keys)).collect();
        state.look_up_source_bumps().await;
        // Then the config files' sources, read-only, each saying where an added source for
        // the same repo takes its place.
        list.extend(file_rows(&state, &projects).await?.iter().map(|s| {
            let mut v = source_json(s, &keys);
            v["shadowed_in"] = shadowed_in(s, &stored, &projects);
            // A file entry that follows a ref: its update PR, or why Axle can't open one.
            v["follows"] = json!((!s.reference.is_empty()).then_some(&s.reference));
            let bump = state.source_bumps.for_row(s);
            v["update_pr"] = match &bump {
                Some(sources::bumps::BumpState::Open { number, url }) => {
                    json!({ "number": number, "url": url })
                }
                _ => Value::Null,
            };
            v["warning"] = match bump {
                Some(sources::bumps::BumpState::Blocked(why)) => json!(why),
                _ => Value::Null,
            };
            v
        }));
        Ok::<_, StoreError>(list)
    }
    .await;
    match r {
        Ok(v) => Json(v).into_response(),
        Err(e) => error(e),
    }
}

/// Where an added source for `file_row`'s repo takes its place, so the file's copy is not
/// served there (`skills::shadows`, as on the Agent context page): `null` nowhere, `"all"`
/// everywhere the row applies, else the project keys.
fn shadowed_in(
    file_row: &AgentSource,
    stored: &[AgentSource],
    projects: &[crate::domain::Project],
) -> Value {
    let shadowed = |p: Option<&crate::domain::Project>| {
        stored.iter().any(|x| {
            x.repo.eq_ignore_ascii_case(&file_row.repo)
                && !crate::service::skills::official_pending(x)
                && crate::service::skills::shadows(x, p)
        })
    };
    if shadowed(None) {
        return json!("all");
    }
    let keys: Vec<&str> = projects
        .iter()
        .filter(|p| crate::service::skills::layer(file_row, Some(p)).is_some() && shadowed(Some(p)))
        .map(|p| p.key.as_str())
        .collect();
    let named = file_row.applies_to.as_array().map(Vec::len);
    match keys.len() {
        0 => Value::Null,
        // Every project the row names is registered and shadowed.
        n if named == Some(n) => json!("all"),
        _ => json!(keys),
    }
}

/// The config files' sources: the workspace file's entries as written (also those for
/// projects not registered yet), then each project's, once each.
async fn file_rows(
    state: &AppState,
    projects: &[crate::domain::Project],
) -> Result<Vec<AgentSource>, StoreError> {
    let live = state.store.live_config_snapshots().await?;
    let mut seen = std::collections::HashSet::new();
    let mut rows = Vec::new();
    let workspace = crate::service::skills::file_entries(&live, None);
    let per_project = projects
        .iter()
        .flat_map(|p| crate::service::skills::file_sources(&live, Some(p)).0);
    for s in workspace.into_iter().chain(per_project) {
        let key = (
            s.origin.clone(),
            s.repo.clone(),
            s.path.clone(),
            s.applies_to.to_string(),
        );
        if seen.insert(key) {
            rows.push(s);
        }
    }
    Ok(rows)
}

/// A repo not subscribed here but named in a config file: say it is read-only, not missing.
async fn read_only(state: &AppState, repo: &str, e: StoreError) -> StoreError {
    if !matches!(e, StoreError::NotFound(_)) {
        return e;
    }
    let Ok(projects) = state.store.list_projects().await else {
        return e;
    };
    let Ok(rows) = file_rows(state, &projects).await else {
        return e;
    };
    match rows.iter().find(|s| s.repo.eq_ignore_ascii_case(repo)) {
        Some(s) => StoreError::Invalid(format!(
            "{} comes from {}: it is read-only here; change it in its file",
            s.repo,
            s.origin.as_deref().unwrap_or("a config file")
        )),
        None => e,
    }
}

/// `"all"`, or project keys turned into the ids the store keeps.
async fn applies_to_ids(state: &AppState, applies_to: &Value) -> Result<Value, StoreError> {
    if applies_to == "all" {
        return Ok(applies_to.clone());
    }
    let keys = applies_to
        .as_array()
        .filter(|a| !a.is_empty())
        .ok_or_else(|| {
            StoreError::Invalid("applies_to must be \"all\" or a list of project keys".into())
        })?;
    let mut ids = Vec::with_capacity(keys.len());
    for key in keys {
        let key = key
            .as_str()
            .ok_or_else(|| StoreError::Invalid("project keys are strings".into()))?;
        let project = state
            .store
            .get_project_by_key(key)
            .await?
            .ok_or_else(|| StoreError::Invalid(format!("no project {key:?}")))?;
        ids.push(Value::String(project.id.to_string()));
    }
    Ok(Value::Array(ids))
}

async fn add(State(state): State<AppState>, Json(b): Json<AddBody>) -> Response {
    let applies_to = match applies_to_ids(&state, &b.applies_to).await {
        Ok(v) => v,
        Err(e) => return error(e),
    };
    let forge = super::registry_admin::read_forge(&state);
    let r = sources::add(
        &*state.store,
        forge.transport(),
        &b.repo,
        b.mode,
        applies_to,
        b.replace,
        state.clock.now(),
    )
    .await;
    with_check(&state, r).await
}

async fn refresh(State(state): State<AppState>, Json(b): Json<RepoBody>) -> Response {
    let forge = super::registry_admin::read_forge(&state);
    let r = match sources::refresh(&*state.store, forge.transport(), &b.repo, state.clock.now())
        .await
    {
        Err(e) => Err(read_only(&state, &b.repo, e).await),
        ok => ok,
    };
    with_check(&state, r).await
}

async fn remove(State(state): State<AppState>, Json(b): Json<RepoBody>) -> Response {
    let r = async {
        let keys = project_keys(&state).await?;
        let s = match sources::remove_repo(&*state.store, &b.repo, state.clock.now()).await {
            Err(e) => return Err(read_only(&state, &b.repo, e).await),
            Ok(s) => s,
        };
        Ok::<_, StoreError>(source_json(&s, &keys))
    }
    .await;
    match r {
        Ok(v) => Json(v).into_response(),
        Err(e) => error(e),
    }
}

async fn validate(State(state): State<AppState>, Json(b): Json<RepoBody>) -> Response {
    let forge = super::registry_admin::read_forge(&state);
    match sources::check(forge.transport(), &b.repo).await {
        Ok(c) => Json(checked_json(&c)).into_response(),
        Err(e) => error(e),
    }
}

async fn disable(State(state): State<AppState>, Json(b): Json<SwitchBody>) -> Response {
    switch(&state, b, true).await
}

async fn enable(State(state): State<AppState>, Json(b): Json<SwitchBody>) -> Response {
    switch(&state, b, false).await
}

/// Stores the project's disable of the source or skill, or clears it. A disable needs a
/// subscribed source, so a typo is an error rather than a switch that does nothing.
async fn switch(state: &AppState, b: SwitchBody, off: bool) -> Response {
    use crate::service::skills::{KIND_SKILL, KIND_SOURCE};
    let r = async {
        let project = state
            .store
            .get_project_by_key(&b.project)
            .await?
            .ok_or_else(|| StoreError::Invalid(format!("no project {:?}", b.project)))?;
        // The stored spelling, so the disable matches what serving compares.
        let subscribed = state
            .store
            .list_sources()
            .await?
            .into_iter()
            .find(|s| s.repo.eq_ignore_ascii_case(b.repo.trim()));
        let repo = match subscribed {
            Some(s) => s.repo,
            None if off => return Err(StoreError::NotFound("source")),
            None => b.repo.trim().to_string(),
        };
        let repo = repo.as_str();
        let (kind, target) = match b.skill.as_deref().map(str::trim) {
            Some(skill) => (KIND_SKILL, skill),
            None => (KIND_SOURCE, repo),
        };
        if target.is_empty() || target.len() > 200 {
            return Err(StoreError::Invalid(
                "name a source repository or a skill".into(),
            ));
        }
        state
            .store
            .set_source_disable(project.id.as_uuid(), kind, target, off, state.clock.now())
            .await?;
        Ok(json!({ "project": project.key, "kind": kind, "target": target, "disabled": off }))
    }
    .await;
    match r {
        Ok(v) => Json(v).into_response(),
        Err(e) => error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_raced_refresh_answers_409_and_says_refresh_again() {
        let r = error(StoreError::Conflict("refresh again".into()));
        assert_eq!(r.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["error"], "conflict");
        assert!(v["detail"].as_str().unwrap().contains("refresh again"));
    }
}
