//! Auto-merge on the task page: the "Why this did not auto-merge" panel (one row per PR, from
//! its newest `auto_merge` decision, which the page reads already) and each PR's Pause
//! auto-merge / Resume button. Shown only while `delivery.auto_merge` is not off for the
//! task's project.

use axum::Extension;
use axum::Form;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::SessionCtx;
use super::views::{UiError, UiResult};
use crate::delivery::engine::decide::auto_merge::{PAUSE_MARK_RULE, pause_marked};
use crate::domain::{PrState, Task, TaskId};
use crate::http::AppState;
use crate::service::settings;
use crate::store::{ActionOutcome, DecisionKind, EngineAction, PrKey};

/// The panel: auto-merge's mode and a row per open GitHub PR of the task.
pub struct AutoMergePanel {
    /// `shadow` or `on`.
    pub mode: &'static str,
    pub rows: Vec<AutoMergeRow>,
}

/// One PR's auto-merge state. `text` can quote GitHub text (paths); askama escapes it.
pub struct AutoMergeRow {
    pub number: i64,
    pub repo: String,
    pub url: String,
    /// The state word, for the chip's class and the tests: `merged`, `queued`, `ready`,
    /// `would-merge`, `waiting`, `blocked`, `paused`, `failed` or `undecided`.
    pub state: &'static str,
    /// The state in words, on the chip.
    pub label: &'static str,
    /// The decision's reason (or what was done).
    pub text: String,
    /// `text` as the panel shows it, summarised when long.
    pub reason: super::reason::ReasonView,
    /// The high-risk paths and the globs they matched, when that is the reason.
    pub globs: Vec<String>,
    /// The PR carries a pause mark.
    pub paused: bool,
}

/// Strips the executor's "already done (…)" wrapper from a repeat of a finished action.
fn done_words(reason: &str) -> &str {
    reason
        .strip_prefix("already done (")
        .and_then(|r| r.strip_suffix(')'))
        .unwrap_or(reason)
}

/// The high-risk `path` matches `glob` pairs a gate reason names.
fn high_globs(text: &str) -> Vec<String> {
    let Some((_, rest)) = text.split_once("is high risk: ") else {
        return Vec::new();
    };
    rest.split(", ")
        .filter(|p| p.contains(" matches "))
        .map(str::to_string)
        .collect()
}

/// A PR's row from its newest `auto_merge` decision (`None`: not decided yet).
fn row_of(a: Option<&EngineAction>) -> (&'static str, &'static str, String) {
    let Some(a) = a else {
        return (
            "undecided",
            "Not decided yet",
            "The delivery engine has not decided on this PR yet.".into(),
        );
    };
    let kind = a.action_kind.as_deref();
    match (a.decision, kind) {
        // A merge, or the audit of one whose result arrived through an observation.
        (DecisionKind::Action, Some("merge_pr" | "merge_stack" | "record_auto_merge")) => {
            let words = done_words(&a.reason).to_string();
            // A send that finished without merging ("failed for good: …", "gave up …") is a
            // failure, whatever its outcome word.
            let failed_send = ["failed", "gave up", "attempt "]
                .iter()
                .any(|w| words.starts_with(w));
            let done = !failed_send
                && (a.outcome == ActionOutcome::Done
                    || (a.outcome == ActionOutcome::Skipped
                        && a.reason.starts_with("already done (")));
            if done && words.contains("merge queue") {
                ("queued", "Added to the merge queue", words)
            } else if done {
                ("merged", "Merged by auto-merge", words)
            } else if a.outcome == ActionOutcome::Failed || failed_send {
                ("failed", "Merge attempt failed", a.reason.clone())
            } else {
                ("ready", "Merging", a.reason.clone())
            }
        }
        (DecisionKind::Action, Some("note_auto_merge_blocked")) => {
            let reason = a
                .detail
                .get("reason")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| a.reason.clone());
            ("blocked", "Waits", reason)
        }
        _ => {
            let r = a.reason.clone();
            if r.contains(": would merge ") {
                ("would-merge", "Would merge (shadow)", r)
            } else if r.starts_with("ready, waiting on #") || r.starts_with("ready, but not in") {
                ("waiting", "Ready, waiting", r)
            } else if r.starts_with("ready:") || r.contains("in the merge queue already") {
                ("ready", "Ready", r)
            } else if r.contains("paused") {
                ("paused", "Paused", r)
            } else {
                ("blocked", "Waits", r)
            }
        }
    }
}

/// The panel for `task`, from `actions` (the task's newest decision per PR and rule, which
/// the page reads anyway). One read of the task's PRs and one batched read of their pause
/// marks; `None` while auto-merge is off for the project.
pub async fn panel(
    state: &AppState,
    task: &Task,
    actions: &[EngineAction],
) -> UiResult<Option<AutoMergePanel>> {
    let effective = settings::effective_or_defaults(&*state.store, Some(task.project_id)).await;
    let mode = match effective.auto_merge() {
        "shadow" => "shadow",
        "on" => "on",
        _ => return Ok(None),
    };
    let host = crate::delivery::engine::github::github_host(&state.config.github.api_url);
    let prs: Vec<_> = state
        .store
        .task_prs(&[task.id])
        .await?
        .into_iter()
        .filter(|p| p.number.is_some())
        .collect();
    let keys: Vec<PrKey> = prs
        .iter()
        .map(|p| PrKey {
            forge: "github".into(),
            host: host.clone(),
            repo_path: p.repo.clone(),
            number: p.number.unwrap_or_default(),
        })
        .collect();
    let marks = state
        .store
        .engine_marks_of_rule(PAUSE_MARK_RULE, &keys)
        .await?;
    let rows = prs
        .iter()
        .zip(&keys)
        .filter(|(p, _)| p.state == PrState::Open || p.state == PrState::Merged)
        .map(|(p, k)| {
            let decision = actions.iter().find(|a| {
                a.rule == "auto_merge"
                    && a.key.number == k.number
                    && a.key.repo_path.eq_ignore_ascii_case(&k.repo_path)
            });
            let (state, label, text) = row_of(decision);
            let own: Vec<_> = marks
                .iter()
                .filter(|m| {
                    m.key.number == k.number && m.key.repo_path.eq_ignore_ascii_case(&k.repo_path)
                })
                .cloned()
                .collect();
            AutoMergeRow {
                number: k.number,
                repo: p.repo.clone(),
                url: p.url.clone(),
                state,
                label,
                globs: high_globs(&text),
                reason: super::reason::ReasonView::of(text.as_str()),
                text,
                paused: pause_marked(&own),
            }
        })
        .collect();
    Ok(Some(AutoMergePanel { mode, rows }))
}

#[derive(Deserialize)]
pub struct PauseForm {
    pr: i64,
    #[serde(default)]
    repo: String,
    /// `true`: pause; anything else resumes.
    #[serde(default)]
    paused: String,
}

/// **Pause auto-merge** / **Resume** on one PR of the task (CSRF-checked POST).
pub async fn pause(
    State(state): State<AppState>,
    Extension(_session): Extension<SessionCtx>,
    Path(id): Path<String>,
    Form(form): Form<PauseForm>,
) -> UiResult<Response> {
    let id: TaskId = id.parse().map_err(|_| UiError::NotFound("No such task."))?;
    let task = state
        .store
        .get_task(id)
        .await?
        .ok_or(UiError::NotFound("No such task."))?;
    let effective = settings::effective_or_defaults(&*state.store, Some(task.project_id)).await;
    if effective.auto_merge() == "off" {
        return Err(UiError::Invalid(
            "Auto-merge is off for this project (delivery.auto_merge).".into(),
        ));
    }
    let pr = state
        .store
        .task_prs(&[task.id])
        .await?
        .into_iter()
        .find(|p| p.number == Some(form.pr) && (form.repo.is_empty() || p.repo == form.repo))
        .ok_or(UiError::NotFound("No such PR on this task."))?;
    let key = PrKey {
        forge: "github".into(),
        host: crate::delivery::engine::github::github_host(&state.config.github.api_url),
        repo_path: pr.repo.clone(),
        number: form.pr,
    };
    state
        .delivery
        .set_auto_merge_paused(
            state.merger.as_deref(),
            &task,
            &pr,
            &key,
            form.paused == "true",
        )
        .await
        .map_err(|e| UiError::Internal(e.to_string()))?;
    // The engine reads the mark on its next pass; nudge it so the decision follows soon.
    if state.engine_handle.is_some()
        && let Some(repo) = crate::delivery::links::RepoRef::parse(&pr.repo)
    {
        let host = crate::delivery::engine::github::github_host(&state.config.github.api_url);
        state.bus.nudge_engine(&host, &repo).await?;
    }
    Ok(Redirect::to(&format!("/ui/tasks/{id}#auto-merge")).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_risk_reasons_list_their_globs() {
        assert_eq!(
            high_globs(
                "PR #9 is high risk: `src/store/a.rs` matches `src/store/**`, `Cargo.toml` \
                 matches `Cargo.toml`"
            ),
            [
                "`src/store/a.rs` matches `src/store/**`",
                "`Cargo.toml` matches `Cargo.toml`"
            ]
        );
        assert!(high_globs("CI is failing on PR #9").is_empty());
        assert_eq!(
            done_words("already done (PR #9 merged by auto-merge)"),
            "PR #9 merged by auto-merge"
        );
    }
}
