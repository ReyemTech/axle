//! Guarded replies to GitHub review threads.

use std::sync::Arc;

use crate::clock::Clock;
use crate::delivery::github::client::{GhError, GithubClient, Poster};
use crate::delivery::links::RepoRef;
use crate::domain::{TaskId, TaskStatus};
use crate::service::identity::Resolved;
use crate::store::Store;

#[derive(Debug, thiserror::Error)]
pub enum ReplyError {
    #[error("task not found")]
    NotFound,
    #[error("the caller must own the active task")]
    NotOwner,
    #[error("task has no linked GitHub pull request")]
    NoLinkedPr,
    #[error("review thread does not belong to the task's pull requests")]
    ThreadMismatch,
    #[error("reply body must contain between 1 and 10000 bytes")]
    InvalidBody,
    #[error("verdict must be `invalid` or `stale`")]
    InvalidVerdict,
    #[error(transparent)]
    Store(#[from] crate::store::StoreError),
    #[error(transparent)]
    GitHub(#[from] GhError),
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ReplyOutcome {
    pub reply_as: &'static str,
    pub replied: bool,
    pub resolved: bool,
    pub fallback: Option<String>,
    pub partial: bool,
    /// With a verdict: the hidden marker the reply carries. Under a fallback, end the reply
    /// you post with it, so Axle reads the verdict.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verdict_marker: Option<String>,
}

pub struct ReviewThreadReplyService {
    store: Arc<dyn Store>,
    github: Arc<GithubClient>,
    clock: Arc<dyn Clock>,
}

impl ReviewThreadReplyService {
    pub fn new(store: Arc<dyn Store>, github: Arc<GithubClient>, clock: Arc<dyn Clock>) -> Self {
        Self {
            store,
            github,
            clock,
        }
    }

    pub async fn reply(
        &self,
        me: &Resolved,
        task_id: TaskId,
        thread: &str,
        body: &str,
        resolve: bool,
        verdict: Option<&str>,
    ) -> Result<ReplyOutcome, ReplyError> {
        if body.trim().is_empty() || body.len() > 10_000 {
            return Err(ReplyError::InvalidBody);
        }
        let marker = match verdict {
            None => None,
            Some(v) if crate::delivery::engine::review::VERDICTS.contains(&v) => {
                Some(crate::delivery::engine::review::verdict_marker(v))
            }
            Some(_) => return Err(ReplyError::InvalidVerdict),
        };
        // A fallback reply is posted by the caller: it must carry the marker itself.
        let fallback = |text: &str| match &marker {
            Some(m) => format!("{text} End the reply with this line: {m}"),
            None => text.to_string(),
        };
        let task = self
            .store
            .get_task(task_id)
            .await?
            .ok_or(ReplyError::NotFound)?;
        let current_owner = task.owner_agent_id == Some(me.agent.id)
            && task.owner_session_id == Some(me.session.id);
        let active = match task.status {
            TaskStatus::Claimed => task
                .lease_expires_at
                .is_some_and(|until| until > self.clock.now()),
            // Review tasks keep their owner session but deliberately have no running lease.
            TaskStatus::Review => true,
            _ => false,
        };
        if !current_owner || !active {
            return Err(ReplyError::NotOwner);
        }
        // Every PR of the task's stack; a PR follow-up subtask has none, so it takes the one PR
        // its round tag names.
        let mut prs = self.store.task_prs(&[task_id]).await?;
        if prs.is_empty()
            && let Some((_, pr)) =
                crate::service::delivery::followup::pr_task(&*self.store, &task).await?
        {
            prs.push(pr);
        }
        let mut repos: Vec<(RepoRef, Vec<i64>)> = Vec::new();
        for pr in &prs {
            let (Some(number), Some(repo)) = (pr.number, RepoRef::parse(&pr.repo)) else {
                continue;
            };
            match repos.iter_mut().find(|(r, _)| *r == repo) {
                Some((_, numbers)) => numbers.push(number),
                None => repos.push((repo, vec![number])),
            }
        }
        // The current PR's repo first: the common case then costs one request.
        if let Some(current) = self
            .store
            .task_pr(task_id)
            .await?
            .and_then(|p| RepoRef::parse(&p.repo))
            && let Some(i) = repos.iter().position(|(r, _)| *r == current)
        {
            repos[..=i].rotate_right(1);
        }
        if repos.is_empty() {
            return Err(ReplyError::NoLinkedPr);
        }
        // A repo's credentials may not see another repo's thread: keep trying after any error.
        let mut found = None;
        let mut first_err = None;
        for (repo, numbers) in repos {
            match self.github.review_thread_pr(&repo, thread).await {
                Ok(n) if numbers.contains(&n) => {
                    found = Some(repo);
                    break;
                }
                Ok(_) | Err(GhError::NotFound) => {}
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        let repo = match (found, first_err) {
            (Some(repo), _) => repo,
            (None, Some(e)) => return Err(e.into()),
            (None, None) => return Err(ReplyError::ThreadMismatch),
        };
        let effective =
            crate::service::settings::effective(self.store.as_ref(), Some(task.project_id)).await?;
        let reply_as = effective.review_reply_as();
        if reply_as == "agent" {
            return Ok(ReplyOutcome {
                reply_as: "agent",
                replied: false,
                resolved: false,
                fallback: Some(fallback("Reply and resolve with your GitHub login.")),
                partial: false,
                verdict_marker: marker.clone(),
            });
        }
        // The verdict sits above the attribution line, which must stay last before Axle's
        // reply marker (`engine::review::is_axle_reply`).
        let attributed = format!(
            "{}{}\n\n— {}/{} · {}\n{}",
            body.trim(),
            marker
                .as_deref()
                .map_or_else(String::new, |m| format!("\n\n{m}")),
            me.agent.host,
            me.agent.harness,
            crate::domain::short_id(task_id),
            crate::delivery::engine::review::AXLE_REVIEW_REPLY_MARKER
        );
        let poster = if reply_as == "pat" {
            Poster::Pat(crate::delivery::github::credentials::ReviewContext::of(
                &task,
            ))
        } else {
            Poster::Write
        };
        // The PR lookup and settings read above may take time. Re-read ownership and the
        // lease immediately before crossing the GitHub mutation boundary so a task handed
        // to another session cannot be acted on by its former owner.
        let latest = self
            .store
            .get_task(task_id)
            .await?
            .ok_or(ReplyError::NotFound)?;
        let still_active = match latest.status {
            TaskStatus::Claimed => latest
                .lease_expires_at
                .is_some_and(|until| until > self.clock.now()),
            TaskStatus::Review => true,
            _ => false,
        };
        if latest.owner_agent_id != Some(me.agent.id)
            || latest.owner_session_id != Some(me.session.id)
            || !still_active
        {
            return Err(ReplyError::NotOwner);
        }
        match self
            .github
            .reply_review_thread(&repo, thread, &attributed, resolve, poster)
            .await
        {
            Ok(resolved) => Ok(ReplyOutcome {
                reply_as,
                replied: true,
                resolved,
                fallback: None,
                partial: false,
                verdict_marker: marker.clone(),
            }),
            Err(GhError::MissingPullRequestWrite) if reply_as == "app" => Ok(ReplyOutcome {
                reply_as: "agent",
                replied: false,
                resolved: false,
                fallback: Some(fallback(
                    "The GitHub App lacks Pull requests: write; reply and resolve with your GitHub login.",
                )),
                partial: false,
                verdict_marker: marker.clone(),
            }),
            Err(GhError::ReplyPostedResolveFailed) => Ok(ReplyOutcome {
                reply_as,
                replied: true,
                resolved: false,
                fallback: Some("The reply was posted, but resolving the thread failed.".into()),
                partial: true,
                verdict_marker: marker.clone(),
            }),
            Err(e) => Err(e.into()),
        }
    }
}
