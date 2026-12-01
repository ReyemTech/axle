//! `delivery.auto_complete`: the GitHub poller finishes a task its agent left `claimed`.
//!
//! - **Clean PR.** A `claimed` task whose open PR's head has green CI, a review, and no
//!   unresolved review threads is completed (`complete_task`, as `task_complete` does).
//! - **Merged PR.** A `claimed` or `blocked` task whose PR was merged into the default branch
//!   is completed whatever its review said: the merge is the owner's decision.
//! - **Reverse.** A `delivering` task before Merged whose open PR gets a review thread after
//!   the completion that is unresolved and not outdated goes back to `claimed` for its owner,
//!   who is woken as for any review. A merge never reopens anything.
//!
//! Every move is a guarded store write (status, owner session, `version`), so the same
//! state polled twice writes once. The verdict itself (`verdict`) is pure.

use time::OffsetDateTime;
use uuid::Uuid;

use super::{DeliveryError, DeliveryService};
use crate::delivery::github::api::{GqlPull, parse_time};
use crate::domain::{
    Actor, CiState, DeliveryStage, PrState, Task, TaskEvent, TaskEventKind, TaskPr, TaskStatus,
    WakeTrigger,
};
use crate::service::settings;
use crate::service::tasks::TaskError;
use crate::store::{CompleteRequest, LeaseUpdate, TransitionRequest, completes_into_delivering};

/// What one GraphQL read says of a PR's review state, reduced to what the rules need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub head_sha: String,
    pub open: bool,
    pub draft: bool,
    /// GitHub says the PR conflicts with its base (`UNKNOWN` is not a conflict).
    pub conflicting: bool,
    /// A review on the head by someone other than the PR's author, or a bot's receipt for it.
    pub reviewed_on_head: bool,
    /// A reviewer's latest decision is `CHANGES_REQUESTED`.
    pub changes_requested: bool,
    /// Every thread was read (no further page).
    pub threads_complete: bool,
    pub threads: Vec<ThreadSeen>,
}

/// One review thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadSeen {
    pub resolved: bool,
    pub outdated: bool,
    /// When its first comment was written; `None` when GitHub did not say.
    pub opened_at: Option<OffsetDateTime>,
}

impl Verdict {
    /// Clean on its head: open, not a draft, not conflicting with its base, reviewed there, no change request, every thread
    /// read and resolved (outdated ones too). CI is the caller's (the stored word).
    pub fn clean(&self) -> bool {
        self.open
            && !self.draft
            && !self.conflicting
            && self.reviewed_on_head
            && !self.changes_requested
            && self.threads_complete
            && self.threads.iter().all(|t| t.resolved)
    }

    /// The unresolved threads still on the diff that were opened after `since`.
    pub fn new_findings(&self, since: OffsetDateTime) -> usize {
        self.threads
            .iter()
            .filter(|t| !t.resolved && !t.outdated && t.opened_at.is_some_and(|at| at > since))
            .count()
    }
}

/// The verdict of `p`.
pub fn verdict(p: &GqlPull) -> Verdict {
    use std::collections::HashMap;
    let head = p.head_ref_oid.to_ascii_lowercase();
    let author = p.author.as_ref().map(|a| a.login.as_str());
    let reviewed_by_review = p.reviews.nodes.iter().any(|r| {
        let who = r.author.as_ref().map(|a| a.login.as_str());
        matches!(r.state.as_str(), "APPROVED" | "COMMENTED")
            && who.is_some()
            && who != author
            && r.commit
                .as_ref()
                .is_some_and(|c| c.oid.eq_ignore_ascii_case(&head))
    });
    let reviewed_by_receipt = p.comments.nodes.iter().any(|c| {
        c.author
            .as_ref()
            .is_some_and(|a| a.typename.as_deref() == Some("Bot"))
            && receipt_commits(&c.body)
                .iter()
                .any(|sha| head.starts_with(sha.as_str()))
    });
    let mut latest: HashMap<&str, &str> = HashMap::new();
    for r in &p.reviews.nodes {
        if let Some(who) = r.author.as_ref().map(|a| a.login.as_str())
            && matches!(
                r.state.as_str(),
                "APPROVED" | "CHANGES_REQUESTED" | "DISMISSED"
            )
        {
            latest.insert(who, r.state.as_str());
        }
    }
    let threads: Vec<ThreadSeen> = p
        .review_threads
        .nodes
        .iter()
        .map(|t| ThreadSeen {
            resolved: t.is_resolved,
            outdated: t.is_outdated,
            opened_at: t
                .comments
                .nodes
                .first()
                .and_then(|c| parse_time(c.created_at.as_deref())),
        })
        .collect();
    Verdict {
        head_sha: head,
        open: p.state == "OPEN",
        draft: p.is_draft,
        conflicting: p.mergeable.as_deref() == Some("CONFLICTING"),
        reviewed_on_head: reviewed_by_review || reviewed_by_receipt,
        changes_requested: latest.values().any(|s| *s == "CHANGES_REQUESTED"),
        threads_complete: !p.review_threads.page_info.has_next_page
            && threads.len() as i64 >= p.review_threads.total_count,
        threads,
    }
}

/// The commits a review bot's conversation comment says it reviewed, lowercased: Codex's
/// receipt (`Reviewed commit: `<sha or prefix>``) and its summary's machine-readable state
/// (`codex-review-state:v1 {"code_review": {"commit_sha": …, "status": "completed"}}`). A
/// prefix shorter than 7 characters, or anything not hex, is ignored.
pub fn receipt_commits(body: &str) -> Vec<String> {
    let sha = |s: &str| {
        let s = s.trim().to_ascii_lowercase();
        (s.len() >= 7 && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_hexdigit())).then_some(s)
    };
    let mut out = Vec::new();
    for (i, _) in body.match_indices("Reviewed commit:") {
        let rest = &body[i + "Reviewed commit:".len()..];
        if let Some(open) = rest.find('`')
            && rest[..open]
                .trim_matches(|c: char| c.is_whitespace() || c == '*')
                .is_empty()
            && let Some(len) = rest[open + 1..].find('`')
            && let Some(s) = sha(&rest[open + 1..open + 1 + len])
        {
            out.push(s);
        }
    }
    if let Some(i) = body.find("codex-review-state:v1") {
        let rest = &body[i..];
        if let (Some(start), Some(end)) = (rest.find('{'), rest.find("-->"))
            && start < end
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(rest[start..end].trim())
        {
            let review = &v["code_review"];
            if review["status"] == "completed"
                && let Some(s) = review["commit_sha"].as_str().and_then(sha)
            {
                out.push(s);
            }
        }
    }
    out
}

/// How often a merge's completion is tried again after its guard lost a race.
const MERGE_RETRIES: usize = 3;

/// What `apply_pr_verdict` did.
#[derive(Debug, Clone)]
pub enum AutoOutcome {
    /// The task was completed (as it is now).
    Completed(Task),
    /// The task went back to `claimed`.
    Reopened(Task),
    /// The verdict called for a move, but its guarded write lost a race (the task changed
    /// since it was read): nothing was written, and the same verdict should be tried again.
    Missed,
    Nothing,
}

impl DeliveryService {
    /// Whether `delivery.auto_complete` is on for `task`'s project.
    pub async fn auto_complete_on(&self, task: &Task) -> Result<bool, DeliveryError> {
        Ok(settings::effective(&*self.store, Some(task.project_id))
            .await
            .map_err(DeliveryError::Store)?
            .auto_complete())
    }

    /// Applies one GraphQL read of `task`'s PR (`pr` as stored, `v` as just read): completes
    /// a clean `claimed` task, or reopens a `delivering` one with new findings (see the module
    /// comment). Anything else, or the setting off, does nothing.
    pub async fn apply_pr_verdict(
        &self,
        task: &Task,
        pr: &TaskPr,
        v: &Verdict,
    ) -> Result<AutoOutcome, DeliveryError> {
        if !self.auto_complete_on(task).await? {
            return Ok(AutoOutcome::Nothing);
        }
        let (Some(number), Some(head)) = (pr.number, pr.head_sha.as_deref()) else {
            return Ok(AutoOutcome::Nothing);
        };
        // Only the head whose CI Axle read counts; an old clean SHA never does.
        if pr.state != PrState::Open || !v.open || !v.head_sha.eq_ignore_ascii_case(head) {
            return Ok(AutoOutcome::Nothing);
        }
        let short = &head[..head.len().min(7)];
        match task.status {
            // A PR the last single read saw conflicting (`dirty`) is never clean either.
            TaskStatus::Claimed
                if pr.ci_state == CiState::Passing
                    && pr.mergeable.as_deref() != Some("dirty")
                    && v.clean() =>
            {
                let done = self
                    .system_complete(
                        task,
                        &[TaskStatus::Claimed],
                        "Auto-completed: review clean, CI green".into(),
                        format!(
                            "Auto-completed: review clean, CI green. PR #{number} ({}) at \
                             `{short}` has passing CI, a review, and no unresolved review \
                             threads. Delivery tracking (merge, release) carries on from here.",
                            pr.url
                        ),
                        format!(
                            "Auto-completed by Axle: PR #{number} is clean at {short} (CI green, \
                             reviewed, no unresolved review threads). {}",
                            pr.url
                        ),
                        serde_json::json!({ "auto": "clean_pr", "head_sha": head }),
                        &pr.url,
                    )
                    .await?;
                Ok(done.map_or(AutoOutcome::Missed, AutoOutcome::Completed))
            }
            TaskStatus::Delivering => self.reopen_on_findings(task, pr, number, v).await,
            _ => Ok(AutoOutcome::Nothing),
        }
    }

    /// A merge of `task`'s PR into the default branch: a `claimed` or `blocked` task is
    /// completed (into `delivering` at Merged, or `done` when Merged is the last stage),
    /// whatever its review said. `None` when the setting is off or the task is elsewhere.
    ///
    /// The merge is read once: a task already at the project's last stage leaves the
    /// poller's work, so a completion whose guard lost a race (the task changed since it was
    /// read, an edit say) is not left to a later cycle. It is tried again here on a fresh
    /// read, while the task is still `claimed` or `blocked`, up to `MERGE_RETRIES` times;
    /// past that the error keeps the PR's ETag uncommitted.
    pub(super) async fn complete_on_merge(
        &self,
        task: &Task,
        number: i64,
        url: &str,
        merge_sha: Option<&str>,
    ) -> Result<Option<Task>, DeliveryError> {
        if !self.auto_complete_on(task).await? {
            return Ok(None);
        }
        let mut current = task.clone();
        for _ in 0..MERGE_RETRIES {
            if !matches!(current.status, TaskStatus::Claimed | TaskStatus::Blocked) {
                return Ok(None);
            }
            if let Some(done) = self
                .system_complete(
                    &current,
                    &[TaskStatus::Claimed, TaskStatus::Blocked],
                    "Auto-completed: PR merged".into(),
                    format!(
                        "Auto-completed: PR merged. PR #{number} ({url}) was merged into the \
                         default branch while this task was still {}, so Axle completed it. \
                         Delivery tracking (release, deploy) carries on from here.",
                        current.status
                    ),
                    format!("Auto-completed by Axle: PR #{number} was merged. {url}"),
                    serde_json::json!({ "auto": "merged", "merge_commit_sha": merge_sha }),
                    url,
                )
                .await?
            {
                return Ok(Some(done));
            }
            current = self
                .store
                .get_task(task.id)
                .await?
                .ok_or(TaskError::NotFound)?;
        }
        Err(TaskError::LeaseLost.into())
    }

    /// `task_complete`'s write on the owner's behalf: guarded by `from`, the owner session
    /// and the version read, with the thread note in the same transaction. `None` when the
    /// guard missed (the task moved since it was read).
    #[allow(clippy::too_many_arguments)]
    async fn system_complete(
        &self,
        task: &Task,
        from: &[TaskStatus],
        subject: String,
        body: String,
        summary: String,
        extra: serde_json::Value,
        url: &str,
    ) -> Result<Option<Task>, DeliveryError> {
        let now = self.clock.now();
        let note = self.system_note(task, subject, body, false);
        let mut payload = serde_json::json!({
            "summary": summary,
            "changed_files": [],
            "tests": null,
            "links": [url],
        });
        if let (Some(p), Some(e)) = (payload.as_object_mut(), extra.as_object()) {
            p.extend(e.clone());
        }
        let req = CompleteRequest {
            transition: TransitionRequest {
                task: task.id,
                from: from.to_vec(),
                to: Some(TaskStatus::Done),
                owner: task.owner_session_id,
                lease: LeaseUpdate::Clear,
                clear_owner: false,
                now,
                token: None,
                event: TaskEvent {
                    id: Uuid::now_v7(),
                    task_id: task.id,
                    at: now,
                    actor: Actor::Human,
                    kind: TaskEventKind::Done,
                    note: Some(summary),
                    payload: Some(payload),
                },
                plan_from: None,
                plan_to: None,
                message: Some(note.clone()),
                latest_plan: None,
                archive_plans: false,
                block: None,
                unblock: Some(self.unblock_rule()),
                version: Some(task.version),
                sanctioned: None,
            },
            link: None,
        };
        let Some(done) = self.store.complete_task(&req).await? else {
            return Ok(None);
        };
        let t = &done.transitioned;
        self.notifier().message_created(&note).await;
        self.publish_unblocked(&t.unblocked).await;
        self.notifier()
            .announce(
                &t.task,
                TaskEventKind::Done,
                req.transition.event.note.as_deref(),
                Actor::Human,
                None,
                &t.children_complete,
                &t.ancestors,
            )
            .await;
        Ok(Some(t.task.clone()))
    }

    /// The reverse path: `task` is `delivering` before Merged, and review threads opened after
    /// its completion are unresolved on the head. Back to `claimed` for its owner (a fresh
    /// lease), a high-importance note, a `reopened` event, and the review wake.
    async fn reopen_on_findings(
        &self,
        task: &Task,
        pr: &TaskPr,
        number: i64,
        v: &Verdict,
    ) -> Result<AutoOutcome, DeliveryError> {
        let own = self
            .store
            .task_stages(task.id)
            .await?
            .iter()
            .map(|r| r.stage)
            .max();
        if task.delivery_stage.max(own) >= Some(DeliveryStage::Merged)
            || task.owner_session_id.is_none()
        {
            return Ok(AutoOutcome::Nothing);
        }
        let Some(completed_at) = self
            .store
            .task_events(task.id)
            .await?
            .iter()
            .rev()
            .find(|e| completes_into_delivering(e))
            .map(|e| e.at)
        else {
            return Ok(AutoOutcome::Nothing);
        };
        let found = v.new_findings(completed_at);
        if found == 0 {
            return Ok(AutoOutcome::Nothing);
        }
        let now = self.clock.now();
        let threads = if found == 1 {
            "1 unresolved review thread".to_string()
        } else {
            format!("{found} unresolved review threads")
        };
        let note = self.system_note(
            task,
            format!("Back to claimed: new review findings on PR #{number}"),
            format!(
                "Back to claimed: a review after this task was completed left {threads} on PR \
                 #{number} ({}). Address them (or resolve the threads), then complete the task \
                 again; Axle completes it by itself once the head is clean.",
                pr.url
            ),
            true,
        );
        let req = TransitionRequest {
            task: task.id,
            from: vec![TaskStatus::Delivering],
            to: Some(TaskStatus::Claimed),
            owner: task.owner_session_id,
            lease: LeaseUpdate::Set(now + task.lease_ttl.unwrap_or(self.lease_ttl)),
            clear_owner: false,
            now,
            token: None,
            event: TaskEvent {
                id: Uuid::now_v7(),
                task_id: task.id,
                at: now,
                actor: Actor::Human,
                kind: TaskEventKind::Reopened,
                note: Some(format!(
                    "{threads} on PR #{number} after completion; back to claimed"
                )),
                payload: Some(serde_json::json!({
                    "number": number,
                    "head_sha": v.head_sha,
                    "threads": found,
                })),
            },
            plan_from: None,
            plan_to: None,
            message: Some(note.clone()),
            latest_plan: None,
            archive_plans: false,
            block: None,
            unblock: None,
            version: Some(task.version),
            sanctioned: None,
        };
        let Some(back) = self.store.transition_task(&req).await? else {
            return Ok(AutoOutcome::Missed);
        };
        self.notifier().message_created(&note).await;
        self.notifier()
            .announce(
                &back.task,
                TaskEventKind::Reopened,
                req.event.note.as_deref(),
                Actor::Human,
                None,
                &back.children_complete,
                &back.ancestors,
            )
            .await;
        self.wake_for_github(&back.task, WakeTrigger::ReviewActivity)
            .await;
        Ok(AutoOutcome::Reopened(back.task))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::github::api::GqlResponse;
    use serde_json::json;

    const HEAD: &str = "324d055fd60a83401e6d79767ec44871d1ccf699";

    fn pull(reviews: Value, comments: Value, threads: Value, more: bool) -> GqlPull {
        let n = threads.as_array().map_or(0, Vec::len);
        let r: GqlResponse = serde_json::from_value(json!({ "data": { "repository": {
            "pullRequest": {
                "state": "OPEN", "isDraft": false, "headRefOid": HEAD,
                "author": { "login": "agent" },
                "reviews": { "nodes": reviews },
                "comments": { "nodes": comments },
                "reviewThreads": {
                    "totalCount": n, "pageInfo": { "hasNextPage": more }, "nodes": threads
                }
            }
        }}}))
        .unwrap();
        r.data.unwrap().repository.unwrap().pull_request.unwrap()
    }

    use serde_json::Value;

    fn review(who: &str, state: &str, sha: &str) -> Value {
        json!({ "state": state, "author": { "login": who }, "commit": { "oid": sha } })
    }

    fn thread(resolved: bool, outdated: bool, at: &str) -> Value {
        json!({ "isResolved": resolved, "isOutdated": outdated,
                "comments": { "nodes": [{ "createdAt": at }] } })
    }

    #[test]
    fn a_review_on_the_head_by_someone_else_counts() {
        let v = verdict(&pull(
            json!([review("codex", "COMMENTED", HEAD)]),
            json!([]),
            json!([thread(true, false, "2026-11-30T04:00:00Z")]),
            false,
        ));
        assert!(v.reviewed_on_head && v.clean(), "{v:?}");
        // The author's own reply (a COMMENTED review) is not a review.
        let v = verdict(&pull(
            json!([review("agent", "COMMENTED", HEAD)]),
            json!([]),
            json!([]),
            false,
        ));
        assert!(!v.reviewed_on_head);
        // A review of an older commit says nothing of the head.
        let v = verdict(&pull(
            json!([review("codex", "APPROVED", "e2c79055aaaa")]),
            json!([]),
            json!([]),
            false,
        ));
        assert!(!v.clean());
    }

    #[test]
    fn a_bot_receipt_for_the_head_counts() {
        let receipt = "<!-- codex-review-receipt:v1 -->\n\nCodex Review: Didn't find any major \
                       issues.\n\n**Reviewed commit:** `324d055fd6`\n";
        let bot = json!([{ "author": { "__typename": "Bot", "login": "chatgpt-codex-connector" },
                           "body": receipt }]);
        let v = verdict(&pull(json!([]), bot, json!([]), false));
        assert!(v.clean(), "{v:?}");
        // The same words from a user (an agent) do not count.
        let user =
            json!([{ "author": { "__typename": "User", "login": "agent" }, "body": receipt }]);
        assert!(!verdict(&pull(json!([]), user, json!([]), false)).reviewed_on_head);
    }

    #[test]
    fn receipts_parse_both_codex_forms() {
        assert_eq!(
            receipt_commits("**Reviewed commit:** `7489CB6A99`"),
            ["7489cb6a99"]
        );
        assert!(receipt_commits("Reviewed commit: `abc`").is_empty());
        assert!(receipt_commits("Reviewed commit: see `7489cb6a99`").is_empty());
        let summary = "<!-- codex-pull-request-review-summary -->\n<!-- codex-review-state:v1 \
                       {\"code_review\":{\"commit_sha\":\"7489cb6a991cf22bf68c6bf35b3335f8aed3522a\",\
                       \"has_any_findings\":true,\"status\":\"completed\"}} -->";
        assert_eq!(
            receipt_commits(summary),
            ["7489cb6a991cf22bf68c6bf35b3335f8aed3522a"]
        );
        assert!(receipt_commits(&summary.replace("completed", "running")).is_empty());
    }

    #[test]
    fn unresolved_threads_and_change_requests_block() {
        let reviewed = json!([review("codex", "COMMENTED", HEAD)]);
        let open = verdict(&pull(
            reviewed.clone(),
            json!([]),
            json!([thread(false, true, "2026-11-30T04:00:00Z")]),
            false,
        ));
        assert!(!open.clean(), "an outdated unresolved thread still blocks");
        let more = verdict(&pull(reviewed.clone(), json!([]), json!([]), true));
        assert!(!more.clean(), "threads beyond one read are unknown");
        let changes = verdict(&pull(
            json!([
                review("codex", "COMMENTED", HEAD),
                review("human", "CHANGES_REQUESTED", "e2c79055aaaa")
            ]),
            json!([]),
            json!([]),
            false,
        ));
        assert!(changes.changes_requested && !changes.clean());
    }

    #[test]
    fn a_conflicting_pr_is_never_clean() {
        let mut p = pull(
            json!([review("codex", "APPROVED", HEAD)]),
            json!([]),
            json!([]),
            false,
        );
        assert!(verdict(&p).clean());
        p.mergeable = Some("CONFLICTING".into());
        assert!(!verdict(&p).clean());
        p.mergeable = Some("UNKNOWN".into());
        assert!(verdict(&p).clean(), "unknown is not a conflict");
    }

    #[test]
    fn new_findings_are_unresolved_current_and_later() {
        let v = verdict(&pull(
            json!([]),
            json!([]),
            json!([
                thread(false, false, "2026-11-30T10:00:00Z"),
                thread(false, true, "2026-11-30T10:00:00Z"),
                thread(true, false, "2026-11-30T10:00:00Z"),
                thread(false, false, "2026-11-30T08:00:00Z"),
            ]),
            false,
        ));
        let since = time::macros::datetime!(2026-11-30 9:00 UTC);
        assert_eq!(v.new_findings(since), 1);
    }
}
