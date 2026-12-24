//! Settings › Config repo: the workspace config repo this scope is bound to and its sync
//! state, read-only (bind with `axl config bind`). Its own page so the Settings page stays
//! as it is.

use askama::Template;
use axum::Extension;
use axum::Form;
use axum::extract::State;
use axum::response::Response;

use super::SessionCtx;
use super::components::{Nav, Shell};
use super::views::{UiResult, html};
use crate::http::AppState;
use crate::settings::ConfigFile;
use crate::store::ConfigBinding;

#[derive(Template)]
#[template(path = "config_repo_preview.html")]
struct PreviewPage {
    shell: Shell,
    csrf: String,
    repo: String,
    branch: String,
    path: &'static str,
    key: String,
    value: String,
    base_sha: String,
    content: String,
    diff: String,
}

#[derive(Template)]
#[template(path = "config_repo_created.html")]
struct CreatedPage {
    shell: Shell,
    url: String,
    number: u64,
}

#[derive(serde::Deserialize)]
pub struct EditForm {
    key: String,
    value: String,
}

#[derive(serde::Deserialize)]
pub struct ConfirmForm {
    key: String,
    value: String,
    base_sha: String,
    content: String,
}

#[derive(Template)]
#[template(path = "config_repo.html")]
struct Page {
    shell: Shell,
    csrf: String,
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
        csrf: session.csrf.clone(),
        live: short(&live_commit),
        synced: short(&binding.as_ref().and_then(|b| b.synced_commit.clone())),
        queued: short(&binding.as_ref().and_then(|b| b.pending_commit.clone())),
        binding,
        pending_changes,
    })
}

/// Builds and displays the exact proposed workspace config file. No write token is minted
/// until the separate confirmation form is submitted.
pub async fn preview(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Form(form): Form<EditForm>,
) -> UiResult<Response> {
    let binding = state.store.get_config_binding().await?.ok_or_else(|| {
        crate::ui::views::UiError::Invalid("Bind a workspace config repo first.".into())
    })?;
    let spec = crate::settings::spec(&form.key)
        .filter(|s| s.from_file)
        .ok_or_else(|| {
            crate::ui::views::UiError::Invalid(
                "This setting cannot be edited through a config file.".into(),
            )
        })?;
    let resolver = state.credentials.as_ref().ok_or_else(|| {
        crate::ui::views::UiError::Invalid("GitHub App credentials are not available.".into())
    })?;
    let repo = crate::delivery::links::RepoRef::parse(&binding.repo).ok_or_else(|| {
        crate::ui::views::UiError::Invalid("The bound repository name is invalid.".into())
    })?;
    let token = resolver.mint_config_pr_token(&repo).await
        .map_err(|e| crate::ui::views::UiError::Invalid(format!("Could not authorize the config PR: {e}")))?
        .ok_or_else(|| crate::ui::views::UiError::Invalid("The bound repository has no active GitHub App installation with config PR permissions.".into()))?;
    let client = resolver.app_client();
    let prior = client
        .read_config_file(&token.token, &binding.repo, "axle.toml", &binding.branch)
        .await
        .map_err(|e| {
            crate::ui::views::UiError::Invalid(format!("Could not read axle.toml: {e}"))
        })?;
    let old = prior
        .as_ref()
        .map_or_else(|| "version = 1\n".to_string(), |p| p.text.clone());
    let updated = update_config(&old, spec.key, &form.value)?;
    let parsed = crate::settings::parse_config(crate::settings::ConfigFile::Workspace, &updated)
        .map_err(|errors| {
            crate::ui::views::UiError::Invalid(format!(
                "The proposed file is invalid: {}",
                errors.join("; ")
            ))
        })?;
    if !parsed.settings.contains_key(spec.key) {
        return Err(crate::ui::views::UiError::Invalid(
            "The proposed setting did not appear in the config file.".into(),
        ));
    }
    html(&PreviewPage {
        shell: Shell::load(&state, &session, Nav::Settings).await?,
        csrf: session.csrf.clone(),
        repo: binding.repo,
        branch: binding.branch,
        path: "axle.toml",
        key: spec.key.to_string(),
        value: form.value,
        base_sha: prior.map_or_else(|| "<absent>".into(), |p| p.sha),
        diff: text_diff(&old, &updated),
        content: updated,
    })
}

/// Opens a pull request after the owner confirms the displayed target and diff. The file is
/// re-read and its base SHA checked before minting a repo-scoped write token.
pub async fn confirm(
    State(state): State<AppState>,
    Extension(_session): Extension<SessionCtx>,
    Form(form): Form<ConfirmForm>,
) -> UiResult<Response> {
    let binding = state.store.get_config_binding().await?.ok_or_else(|| {
        crate::ui::views::UiError::Invalid("The config repo binding was removed.".into())
    })?;
    if !crate::settings::spec(&form.key).is_some_and(|s| s.from_file) {
        return Err(crate::ui::views::UiError::Invalid(
            "The setting is not allowed in a config file.".into(),
        ));
    }
    let parsed =
        crate::settings::parse_config(crate::settings::ConfigFile::Workspace, &form.content)
            .map_err(|e| {
                crate::ui::views::UiError::Invalid(format!(
                    "The proposed file is invalid: {}",
                    e.join("; ")
                ))
            })?;
    let resolver = state.credentials.as_ref().ok_or_else(|| {
        crate::ui::views::UiError::Invalid("GitHub App credentials are not available.".into())
    })?;
    let repo = crate::delivery::links::RepoRef::parse(&binding.repo).ok_or_else(|| {
        crate::ui::views::UiError::Invalid("The bound repository name is invalid.".into())
    })?;
    let token = resolver.mint_config_pr_token(&repo).await
        .map_err(|e| crate::ui::views::UiError::Invalid(format!("Could not authorize the config PR: {e}")))?
        .ok_or_else(|| crate::ui::views::UiError::Invalid("The bound repository has no active GitHub App installation with config PR permissions.".into()))?;
    let current = resolver
        .app_client()
        .read_config_file(&token.token, &binding.repo, "axle.toml", &binding.branch)
        .await
        .map_err(|e| {
            crate::ui::views::UiError::Invalid(format!("Could not read axle.toml: {e}"))
        })?;
    let current_sha = current.as_ref().map_or("<absent>", |p| p.sha.as_str());
    if current_sha != form.base_sha {
        return Err(crate::ui::views::UiError::Invalid(
            "The config branch changed after preview. Review a fresh diff before opening the PR."
                .into(),
        ));
    }
    if !parsed.settings.contains_key(&form.key) {
        return Err(crate::ui::views::UiError::Invalid(
            "The proposed setting is missing from the config file.".into(),
        ));
    }
    let branch = format!("axle/settings-{}", uuid::Uuid::now_v7());
    let title = format!("config: update {}", form.key);
    let body = format!(
        "Proposed from Axle Settings.\n\nChanges `{}` in `axle.toml`.",
        form.key
    );
    let created = resolver
        .app_client()
        .open_config_pull_request(crate::delivery::github::app::ConfigPullRequest {
            token: &token.token,
            repo: &binding.repo,
            path: "axle.toml",
            base: &binding.branch,
            branch: &branch,
            old_sha: current.as_ref().map(|p| p.sha.as_str()),
            content: &form.content,
            title: &title,
            body: &body,
        })
        .await
        .map_err(|e| {
            crate::ui::views::UiError::Invalid(format!("Could not open config PR: {e}"))
        })?;
    let url = url::Url::parse(&created.html_url).map_err(|_| {
        crate::ui::views::UiError::Invalid("GitHub returned an invalid pull request URL.".into())
    })?;
    if url.scheme() != "https" || url.host_str().is_none() {
        return Err(crate::ui::views::UiError::Invalid(
            "GitHub returned an unsafe pull request URL.".into(),
        ));
    }
    html(&CreatedPage {
        shell: Shell::load(&state, &_session, Nav::Settings).await?,
        url: url.to_string(),
        number: created.number,
    })
}

fn update_config(
    original: &str,
    key: &str,
    raw_value: &str,
) -> Result<String, crate::ui::views::UiError> {
    let value = raw_value.parse::<toml_edit::Item>().map_err(|e| {
        crate::ui::views::UiError::Invalid(format!("Enter a valid TOML value: {e}"))
    })?;
    let mut doc = original.parse::<toml_edit::DocumentMut>().map_err(|e| {
        crate::ui::views::UiError::Invalid(format!("The bound axle.toml is invalid: {e}"))
    })?;
    if !doc.contains_key("version") {
        doc["version"] = toml_edit::value(1);
    }
    if !doc.contains_key("settings") {
        doc["settings"] = toml_edit::Item::Table(toml_edit::Table::new());
    }
    let mut table = doc["settings"].as_table_like_mut().ok_or_else(|| {
        crate::ui::views::UiError::Invalid("settings in axle.toml must be a table.".into())
    })?;
    let parts: Vec<_> = key.split('.').collect();
    for part in &parts[..parts.len() - 1] {
        if !table.contains_key(part) {
            table.insert(part, toml_edit::Item::Table(toml_edit::Table::new()));
        }
        table = table
            .get_mut(part)
            .and_then(toml_edit::Item::as_table_like_mut)
            .ok_or_else(|| {
                crate::ui::views::UiError::Invalid(
                    "A setting path conflicts with an existing scalar.".into(),
                )
            })?;
    }
    table.insert(parts[parts.len() - 1], value);
    Ok(doc.to_string())
}

fn text_diff(old: &str, new: &str) -> String {
    similar::TextDiff::from_lines(old, new)
        .unified_diff()
        .context_radius(3)
        .header("axle.toml (base)", "axle.toml (proposed)")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_edit_preserves_other_config_and_validates() {
        let original = "version = 1\n# keep this comment\n\n[settings.work]\nautonomy = \"off\"\n";
        let updated = update_config(original, "work.autonomy", "\"chain\"").unwrap();
        assert!(updated.contains("# keep this comment"));
        let parsed =
            crate::settings::parse_config(crate::settings::ConfigFile::Workspace, &updated)
                .unwrap();
        assert_eq!(parsed.settings["work.autonomy"], serde_json::json!("chain"));
    }

    #[test]
    fn settings_edit_updates_nested_inline_tables() {
        let original =
            "version = 1\n[settings]\nwork = { autonomy = \"off\", idle_minutes = 30 }\n";
        let updated = update_config(original, "work.autonomy", "\"resume\"").unwrap();
        let parsed =
            crate::settings::parse_config(crate::settings::ConfigFile::Workspace, &updated)
                .unwrap();
        assert_eq!(
            parsed.settings["work.autonomy"],
            serde_json::json!("resume")
        );
        assert_eq!(parsed.settings["work.idle_minutes"], serde_json::json!(30));
    }
}
