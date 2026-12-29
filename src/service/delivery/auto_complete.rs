//! `delivery.auto_complete`: the guarded completions and reopen the delivery engine's
//! `auto_complete` rule performs (`delivery::engine::decide::auto_complete` decides).
//!
//! - **Clean stack.** A `claimed` task whose every open PR's head has green CI, a review,
//!   and no unresolved review threads (the others merged, or closed and ignored) is
//!   completed (`complete_task`, as `task_complete` does). An open PR whose review state was
//!   not read this cycle keeps it pending.
//! - **Merged stack.** A `claimed` or `blocked` task whose last open PR was merged into the
//!   default branch (every other PR merged or closed) is completed whatever its review said:
//!   the merge is the owner's decision.
//! - **Released.** A live task (`open`, `claimed`, `blocked` or `review`) whose delivery
//!   finished anyway (its PR reached the last enabled stage with none open, or every child
//!   is done and one delivered) is completed by `complete_released`, a sweep that also
//!   backfills tasks a skipped state change left behind.
//! - **Reverse.** A `delivering` task before Merged whose open PR (any of them) gets a review
//!   thread after the completion that is unresolved and not outdated goes back to `claimed`
//!   for its owner, who is woken as for any review. A merge never reopens anything.
//!
//! Every move is a guarded store write (status, owner session, `version`), so the same
//! state observed twice writes once.

use uuid::Uuid;

use super::{DeliveryError, DeliveryService};
use crate::delivery::engine::decide::ReopenFindings;
use crate::domain::{
    Actor, PrState, Task, TaskEvent, TaskEventKind, TaskPr, TaskStatus, WakeTrigger,
};
use crate::service::settings;
use crate::service::tasks::TaskError;
use crate::store::{CompleteRequest, LeaseUpdate, TransitionRequest};

/// A commit a review bot's conversation comment says it reviewed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    /// Lowercase; may be a prefix (7 characters or more).
    pub sha: String,
    /// From the summary's machine-readable state, which Codex writes for every completed
    /// round, findings or not; a plain receipt is written for a clean round only.
    pub summary: bool,
    /// The summary's `has_any_findings`, when it says.
    pub findings: Option<bool>,
}

/// The commits a review bot's conversation comment says it reviewed: Codex's receipt
/// (`Reviewed commit: `<sha or prefix>``) and its summary's machine-readable state
/// (`codex-review-state:v1 {"code_review": {"commit_sha": …, "status": "completed"}}`). A
/// prefix shorter than 7 characters, or anything not hex, is ignored.
pub fn receipts(body: &str) -> Vec<Receipt> {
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
            out.push(Receipt {
                sha: s,
                summary: false,
                findings: None,
            });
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
                out.push(Receipt {
                    sha: s,
                    summary: true,
                    findings: review["has_any_findings"].as_bool(),
                });
            }
        }
    }
    out
}

/// The commits of `receipts(body)`.
pub fn receipt_commits(body: &str) -> Vec<String> {
    receipts(body).into_iter().map(|r| r.sha).collect()
}

/// " (k of N)" naming `pr`'s place in its task's stack, or nothing for a task with one PR.
pub fn place(pr: &TaskPr) -> String {
    if pr.of > 1 {
        format!(" ({} of {})", pr.position, pr.of)
    } else {
        String::new()
    }
}

/// "1 unresolved review thread", "3 unresolved review threads".
fn threads_text(n: usize) -> String {
    if n == 1 {
        "1 unresolved review thread".to_string()
    } else {
        format!("{n} unresolved review threads")
    }
}

/// A reopen's note subject and body, and its task event's note. Threads opened after the
/// completion are new findings, as before; threads already open at the completion (the
/// agent completed the task itself, so the clean check never ran) are said as such; every
/// thread is named, up to `MAX_REOPEN_NAMES`.
pub fn reopen_note(pr: &TaskPr, number: i64, found: &ReopenFindings) -> (String, String, String) {
    let fresh = found.threads.saturating_sub(found.preexisting);
    let at = place(pr);
    let subject = if found.preexisting > 0 {
        format!("Back to claimed: unresolved review threads on PR #{number}{at}")
    } else {
        format!("Back to claimed: new review findings on PR #{number}{at}")
    };
    let mut why = Vec::new();
    if found.preexisting > 0 {
        why.push(format!(
            "this task was completed while PR #{number}{at} ({}) still had {}",
            pr.url,
            threads_text(found.preexisting)
        ));
    }
    if fresh > 0 {
        why.push(if found.preexisting > 0 {
            format!("a review after the completion left {} more", fresh)
        } else {
            format!(
                "a review after this task was completed left {} on PR #{number}{at} ({})",
                threads_text(fresh),
                pr.url
            )
        });
    }
    let mut body = format!("Back to claimed: {}.", why.join("; "));
    if !found.names.is_empty() {
        let more = found.threads.saturating_sub(found.names.len());
        let tail = if more > 0 {
            format!("\n- and {more} more")
        } else {
            String::new()
        };
        body.push_str(&format!(
            "\n\nUnresolved threads:\n- {}{tail}\n\n",
            crate::mcp::defuse(&found.names.join("\n- "))
        ));
    } else {
        body.push(' ');
    }
    body.push_str(
        "Address them (or resolve the threads), then complete the task again; Axle completes \
         it by itself once the head is clean.",
    );
    let event_note = if found.preexisting > 0 {
        format!(
            "{} on PR #{number} ({} open at completion); back to claimed",
            threads_text(found.threads),
            found.preexisting
        )
    } else {
        format!(
            "{} on PR #{number} after completion; back to claimed",
            threads_text(found.threads)
        )
    };
    (subject, body, event_note)
}

/// How often a merge's completion is tried again after its guard lost a race.
const MERGE_RETRIES: usize = 3;

/// The most completions one `complete_released` pass writes.
const RELEASED_PER_PASS: usize = 50;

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

    /// Completes `task`, whose stack `prs` (its PR rows, in stack order) the engine's
    /// `auto_complete` rule found clean.
    pub(super) async fn complete_clean(
        &self,
        task: &Task,
        prs: &[TaskPr],
    ) -> Result<AutoOutcome, DeliveryError> {
        let open: Vec<&TaskPr> = prs.iter().filter(|p| p.state == PrState::Open).collect();
        let Some(top) = open.last() else {
            return Ok(AutoOutcome::Nothing);
        };
        let (Some(number), Some(head)) = (top.number, top.head_sha.as_deref()) else {
            return Ok(AutoOutcome::Nothing);
        };
        let short = &head[..head.len().min(7)];
        let links: Vec<String> = prs
            .iter()
            .filter(|p| p.state != PrState::Closed)
            .map(|p| p.url.clone())
            .collect();
        let (body, summary) = if let [pr] = open.as_slice() {
            (
                format!(
                    "Auto-completed: review clean, CI green. PR #{number}{} ({}) at `{short}` \
                     has passing CI, a review, and no unresolved review threads. Delivery \
                     tracking (merge, release) carries on from here.",
                    place(pr),
                    pr.url
                ),
                format!(
                    "Auto-completed by Axle: PR #{number}{} is clean at {short} (CI green, \
                     reviewed, no unresolved review threads). {}",
                    place(pr),
                    pr.url
                ),
            )
        } else {
            let names = open
                .iter()
                .map(|p| format!("#{}{}", p.number.unwrap_or_default(), place(p)))
                .collect::<Vec<_>>()
                .join(", ");
            (
                format!(
                    "Auto-completed: review clean, CI green. Every open PR of this task ({names}) \
                     has passing CI, a review on its head, and no unresolved review threads. \
                     Delivery tracking (merge, release) carries on from here.\n\n{}",
                    links.join("\n")
                ),
                format!(
                    "Auto-completed by Axle: PRs {names} are clean (CI green, reviewed, no \
                     unresolved review threads). {}",
                    links.join(" ")
                ),
            )
        };
        let numbers: Vec<i64> = open.iter().filter_map(|p| p.number).collect();
        let done = self
            .system_complete(
                task,
                &[TaskStatus::Claimed],
                "Auto-completed: review clean, CI green".into(),
                body,
                summary,
                serde_json::json!({ "auto": "clean_pr", "head_sha": head, "prs": numbers }),
                &links,
                false,
            )
            .await?;
        Ok(done.map_or(AutoOutcome::Missed, AutoOutcome::Completed))
    }

    /// A merge of `task`'s PR into the default branch: a `claimed` or `blocked` task is
    /// completed (into `delivering` at Merged, or `done` when Merged is the last stage),
    /// whatever its review said. `None` when the setting is off or the task is elsewhere.
    ///
    /// The merge is read once: a task already at the project's last stage leaves the
    /// poller's work, so a completion whose guard lost a race (the task changed since it was
    /// read, an edit say) is not left to a later cycle. It is tried again here on a fresh
    /// read, while the task is still `claimed` or `blocked`, up to `MERGE_RETRIES` times;
    /// past that the error keeps the PR's ETag uncommitted. With `snapshot` (the engine's
    /// decision), each fresh read is put to the lifecycle policy again before it is
    /// written, so a retry never completes a version the policy did not approve.
    pub(super) async fn complete_on_merge(
        &self,
        task: &Task,
        number: i64,
        url: &str,
        merge_sha: Option<&str>,
        snapshot: Option<&crate::delivery::engine::model::PrSnapshot>,
    ) -> Result<Option<Task>, DeliveryError> {
        if !self.auto_complete_on(task).await? {
            return Ok(None);
        }
        let links = vec![url.to_string()];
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
                    &links,
                    false,
                )
                .await?
            {
                return Ok(Some(done));
            }
            // A changed declaration or stack requires a fresh rule decision. Retrying
            // the same PR cannot supply the missing landing evidence.
            if current.expected_prs.is_some() {
                return Ok(None);
            }
            current = self
                .store
                .get_task(task.id)
                .await?
                .ok_or(TaskError::NotFound)?;
            if let Some(snapshot) = snapshot
                && !self.lifecycle.may_auto_complete(&current, snapshot)
            {
                return Ok(None);
            }
        }
        Err(TaskError::LeaseLost.into())
    }

    /// Completes live tasks whose delivery finished while they were not `delivering` (see
    /// `Store::released_stranded`), in projects with `delivery.auto_complete` on: at most
    /// `RELEASED_PER_PASS` per pass, oldest first. Each write is `complete_task` with
    /// `released_only`, so the store re-checks the rule under the task's lock and a task
    /// that moved since it was read is left alone. Returns how many it completed.
    pub async fn complete_released(&self) -> Result<usize, DeliveryError> {
        let mut on = std::collections::HashMap::new();
        let mut done = 0;
        for (task, has_pr) in self.store.released_stranded().await? {
            if done >= RELEASED_PER_PASS {
                break;
            }
            let (enabled, last) = match on.get(&task.project_id) {
                Some(v) => *v,
                None => {
                    let last = self
                        .store
                        .get_project_delivery(task.project_id)
                        .await?
                        .and_then(|d| crate::delivery::stages::last_enabled(&d.stages));
                    let v = (self.auto_complete_on(&task).await?, last);
                    on.insert(task.project_id, v);
                    v
                }
            };
            // A task's own PR not there yet (at Merged waiting for a release): no write to
            // refuse. A PR-less parent shows its children's stage, which may stop short of
            // this project's last one, so the store judges it. The store re-checks every write.
            let short = task
                .delivery_stage
                .is_some_and(|s| last.is_some_and(|l| s < l));
            if !enabled || (has_pr && short) {
                continue;
            }
            let stage = last.map(|s| s.as_str());
            let label = last.map_or("its last delivery stage", |s| s.label());
            if self
                .system_complete(
                    &task,
                    &[
                        TaskStatus::Open,
                        TaskStatus::Claimed,
                        TaskStatus::Blocked,
                        TaskStatus::Review,
                    ],
                    "Auto-completed: released".into(),
                    format!(
                        "Auto-completed: released. This task's delivery reached {label} while \
                         it was still {}, with no PR left open, so Axle completed it.",
                        task.status
                    ),
                    format!("Auto-completed by Axle: delivery reached {label}."),
                    serde_json::json!({ "auto": "released", "stage": stage }),
                    &[],
                    true,
                )
                .await?
                .is_some()
            {
                done += 1;
            }
        }
        Ok(done)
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
        links: &[String],
        released_only: bool,
    ) -> Result<Option<Task>, DeliveryError> {
        let now = self.clock.now();
        let note = self.system_note(task, subject, body, false);
        let mut payload = serde_json::json!({
            "summary": summary,
            "changed_files": [],
            "tests": null,
            "links": links,
        });
        if let (Some(p), Some(e)) = (payload.as_object_mut(), extra.as_object()) {
            p.extend(e.clone());
        }
        let req = CompleteRequest {
            transition: TransitionRequest {
                end_live_run: false,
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
                lease_epoch: None,
                version: Some(task.version),
                sanctioned: None,
                plan_only: None,
            },
            link: None,
            push_head: None,
            child_specs: None,
            released_only,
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

    /// Back to claimed on `found` (on head `head`): the guards on the stage and owner are the
    /// caller's.
    pub(super) async fn reopen_counted(
        &self,
        task: &Task,
        pr: &TaskPr,
        number: i64,
        head: &str,
        found: &ReopenFindings,
    ) -> Result<AutoOutcome, DeliveryError> {
        if found.threads == 0 {
            return Ok(AutoOutcome::Nothing);
        }
        let now = self.clock.now();
        let (subject, body, event_note) = reopen_note(pr, number, found);
        let note = self.system_note(task, subject, body, true);
        let req = TransitionRequest {
            end_live_run: false,
            task: task.id,
            from: vec![TaskStatus::Delivering],
            to: Some(TaskStatus::Claimed),
            owner: task.owner_session_id,
            lease: LeaseUpdate::Set(now + task.lease_ttl.unwrap_or(self.lease_ttl())),
            clear_owner: false,
            now,
            token: None,
            event: TaskEvent {
                id: Uuid::now_v7(),
                task_id: task.id,
                at: now,
                actor: Actor::Human,
                kind: TaskEventKind::Reopened,
                note: Some(event_note),
                payload: Some(serde_json::json!({
                    "number": number,
                    "repo": pr.repo,
                    "head_sha": head,
                    "threads": found.threads,
                    "preexisting": found.preexisting,
                })),
            },
            plan_from: None,
            plan_to: None,
            message: Some(note.clone()),
            latest_plan: None,
            archive_plans: false,
            block: None,
            unblock: None,
            lease_epoch: None,
            version: Some(task.version),
            sanctioned: None,
            plan_only: None,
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
    use crate::domain::CiState;

    const HEAD: &str = "324d055fd60a83401e6d79767ec44871d1ccf699";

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

    fn pr(n: i64, state: PrState, ci: CiState) -> TaskPr {
        use crate::domain::{PrLinkedBy, ProjectId, ReviewState, TaskId};
        TaskPr {
            task_id: TaskId::new(),
            project_id: ProjectId::new(),
            repo: "acme/web".into(),
            number: Some(n),
            url: format!("https://github.com/acme/web/pull/{n}"),
            linked_by: PrLinkedBy::Agent,
            head_ref: Some(format!("feat/{n}")),
            base_ref: Some("main".into()),
            head_sha: Some(HEAD.into()),
            title: None,
            state,
            merged_at: None,
            merge_commit_sha: None,
            ci_state: ci,
            ci_failing: Vec::new(),
            checked_at: None,
            mergeable: Some("clean".into()),
            review_state: ReviewState::None,
            review_comment_cursor: 0,
            review_cursor: 0,
            review_rounds: 0,
            review_marks: Default::default(),
            linked_at: time::macros::datetime!(2026-11-28 10:00 UTC),
            position: 1,
            of: 1,
            stacked_on: None,
            restack_sha: None,
            default_branch: None,
            ci_failing_since: None,
            closed_at: None,
            merge_queue: None,
        }
    }

    #[test]
    fn place_names_the_pr_only_in_a_stack() {
        let mut p = pr(109, PrState::Open, CiState::Passing);
        assert_eq!(place(&p), "");
        p.position = 5;
        p.of = 5;
        assert_eq!(place(&p), " (5 of 5)");
    }
}
