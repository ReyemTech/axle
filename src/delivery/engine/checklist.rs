//! Performs `axle.pr_checklist` (the `pr_checklist` rule, `decide::pr_checklist`): reads the
//! PR's full body, rewrites only its verification section (or appends it once), and records
//! the render in the rule's mark. An unchanged body sends no PATCH; a removed section is
//! never put back.

use std::sync::Arc;

use super::decide::Action;
use super::decide::pr_checklist::{
    BODY_MAX, ExtraItem, RULE, Ticks, append_section, digest, replace_section, ticks_after,
    with_ticks,
};
use super::registry::{ActionHandler, ActionTarget, HandlerOutcome};
use crate::clock::Clock;
use crate::delivery::github::client::GithubClient;
use crate::delivery::links::RepoRef;
use crate::store::{EngineMarkWrite, Store};

pub struct PrChecklistHandler {
    client: Arc<GithubClient>,
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
}

impl PrChecklistHandler {
    pub fn new(client: Arc<GithubClient>, store: Arc<dyn Store>, clock: Arc<dyn Clock>) -> Self {
        Self {
            client,
            store,
            clock,
        }
    }

    async fn mark(
        &self,
        action: &Action,
        target: &ActionTarget<'_>,
        written: &str,
        ticks: &Ticks,
        inserted: bool,
        removed: bool,
    ) -> Result<(), String> {
        let planned = action.kind.detail();
        let detail = serde_json::json!({
            "digest": digest(written),
            "ticks": ticks,
            "ci_green_head": planned["ci_green_head"],
            "seq": planned["seq"],
            "action_key": action.idempotency_key,
            "inserted": inserted,
            "removed": removed,
        });
        let mark = EngineMarkWrite {
            key: target.key,
            head_sha: target.head_sha,
            rule: RULE,
            detail: &detail,
            now: self.clock.now(),
        };
        match self.store.put_engine_mark(&mark).await {
            Ok(true) => Ok(()),
            Ok(false) => self
                .store
                .update_engine_mark(&mark)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        }
    }
}

#[async_trait::async_trait]
impl ActionHandler for PrChecklistHandler {
    fn kind(&self) -> &str {
        super::decide::pr_checklist::KIND
    }

    async fn execute(&self, action: &Action, target: &ActionTarget<'_>) -> HandlerOutcome {
        let Some(repo) = RepoRef::parse(&target.key.repo_path) else {
            return HandlerOutcome::Failed {
                class: "invalid_repo".into(),
                message: "the pull request repository path is invalid".into(),
            };
        };
        let planned = action.kind.detail();
        let Some(section) = planned.get("section").and_then(|v| v.as_str()) else {
            return HandlerOutcome::Failed {
                class: "invalid_checklist".into(),
                message: "the engine's planned checklist could not be read".into(),
            };
        };
        let was_inserted = planned.get("inserted").and_then(|v| v.as_bool()) == Some(true);
        let failed = |e: &crate::delivery::github::client::GhError| HandlerOutcome::Failed {
            class: super::perform::gh_class(e),
            message: e.to_string(),
        };
        let body = match self.client.pr_body(&repo, target.key.number).await {
            Ok(body) => body.unwrap_or_default().replace("\r\n", "\n"),
            Err(e) => return failed(&e),
        };
        // Ticks people made on the PR's extra items are kept: read them from the body, so a
        // re-render never unticks them (`reset_on_push` items untick on a new head).
        let items: Vec<ExtraItem> = planned
            .get("items")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let previous: Ticks = planned
            .get("ticks")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let rendered = planned.get("rendered_head").and_then(|v| v.as_str());
        let ticks = ticks_after(&items, &body, &previous, rendered, target.head_sha);
        let section = with_ticks(section, &items, &ticks, target.head_sha);
        let section = section.as_str();
        // `present`: the body has (or had, once removed) a section of Axle's.
        let (next, present, removed) = match replace_section(&body, section) {
            Some(next) => (next, true, false),
            None if was_inserted => (body.clone(), true, true),
            None => (append_section(&body, section), false, false),
        };
        let mut inserted = present;
        let outcome = if removed {
            HandlerOutcome::Skipped {
                reason: "the verification section was removed from the PR body; Axle does not \
                         put it back"
                    .into(),
            }
        } else if next == body {
            HandlerOutcome::Skipped {
                reason: "the verification section is already current".into(),
            }
        } else if next.chars().count() > BODY_MAX {
            // No mark: the render is not current, so a later pass (a shorter body) retries.
            return HandlerOutcome::Failed {
                class: "body_too_long".into(),
                message: format!("the PR body would be over {BODY_MAX} characters"),
            };
        } else {
            match self
                .client
                .set_pr_body(&repo, target.key.number, &next)
                .await
            {
                Ok(()) => {
                    inserted = true;
                    HandlerOutcome::Done
                }
                Err(e) => return failed(&e),
            }
        };
        if let Err(message) = self
            .mark(action, target, section, &ticks, inserted, removed)
            .await
        {
            return HandlerOutcome::Failed {
                class: "store".into(),
                message,
            };
        }
        outcome
    }
}
