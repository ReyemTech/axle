//! Settings › Config repo: the workspace config repo this scope is bound to and its sync
//! state, read-only (bind with `axl config bind`). Its own page so the Settings page stays
//! as it is.

use askama::Template;
use axum::Extension;
use axum::extract::State;
use axum::response::Response;

use super::SessionCtx;
use super::components::{Nav, Shell};
use super::views::{UiResult, html};
use crate::http::AppState;
use crate::settings::ConfigFile;
use crate::store::ConfigBinding;

#[derive(Template)]
#[template(path = "config_repo.html")]
struct Page {
    shell: Shell,
    binding: Option<ConfigBinding>,
    /// Short commits: in force, last synced, queued by a push.
    live: String,
    synced: String,
    queued: String,
    pending_changes: usize,
}

/// The first 12 characters of a commit, or "none".
fn short(c: &Option<String>) -> String {
    c.as_deref()
        .map_or("none", |c| c.get(..12).unwrap_or(c))
        .to_string()
}

pub async fn page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
) -> UiResult<Response> {
    let binding = state.store.get_config_binding().await?;
    let live_commit = state
        .store
        .live_config_snapshots()
        .await?
        .into_iter()
        .find(|s| s.project_id.is_none() && s.path == ConfigFile::Workspace.path())
        .map(|s| s.commit_sha);
    let pending_changes = state
        .store
        .open_pending_changes()
        .await?
        .iter()
        .filter(|c| c.subject.starts_with("workspace/"))
        .count();
    html(&Page {
        shell: Shell::load(&state, &session, Nav::Settings).await?,
        live: short(&live_commit),
        synced: short(&binding.as_ref().and_then(|b| b.synced_commit.clone())),
        queued: short(&binding.as_ref().and_then(|b| b.pending_commit.clone())),
        binding,
        pending_changes,
    })
}
