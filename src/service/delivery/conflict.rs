//! A linked PR that starts conflicting with its base: the owner of a `claimed` or
//! `delivering` task is told in the thread and woken (`WakeTrigger::PrConflict`), once per
//! PR, head SHA and conflict episode (each PR of a task's stack has its own episodes). CI on a conflicting PR runs little or nothing, so the
//! CI-failing wake would never fire for it.
//!
//! The episode is kept in the task's history: a `pr_conflict` event with `conflicting: true`
//! when GitHub's `mergeable_state` (read from the single-PR endpoint) turns `dirty`, and one
//! with `conflicting: false` when a later read sees any other known word. `unknown` (GitHub
//! still computing) and a list read (no word) say nothing either way.

use uuid::Uuid;

use super::auto_complete::place;
use super::{DeliveryError, DeliveryService};
use crate::domain::{Actor, PrState, Task, TaskEvent, TaskEventKind, TaskStatus, WakeTrigger};
use crate::mcp::defuse;
use crate::store::PrSnapshot;

/// What a `mergeable_state` word says of a conflict: `None` for no information.
pub fn conflict_word(word: Option<&str>) -> Option<bool> {
    match word? {
        "dirty" => Some(true),
        "unknown" => None,
        _ => Some(false),
    }
}

impl DeliveryService {
    /// Records a conflict episode of `task`'s PR from snapshot `s` (see the module comment).
    /// Returns whether the owner was told of a new conflict.
    pub(super) async fn track_conflict(
        &self,
        task: &Task,
        s: &PrSnapshot,
        may_note: bool,
    ) -> Result<bool, DeliveryError> {
        if s.state != PrState::Open
            || !matches!(task.status, TaskStatus::Claimed | TaskStatus::Delivering)
        {
            return Ok(false);
        }
        let Some(conflicting) = conflict_word(s.mergeable.as_deref()) else {
            return Ok(false);
        };
        let events = self.store.task_events(task.id).await?;
        let last = events
            .iter()
            .rev()
            // This PR's episode only: in a stack, each open PR conflicts on its own.
            .find(|e| {
                e.kind == TaskEventKind::PrConflict
                    && e.payload.as_ref().is_some_and(|p| {
                        p["number"].as_i64() == Some(s.number)
                            && p["repo"]
                                .as_str()
                                .is_none_or(|r| r.eq_ignore_ascii_case(&s.repo))
                    })
            })
            .cloned();
        let payload = last.as_ref().and_then(|e| e.payload.as_ref());
        let was = payload.is_some_and(|p| p["conflicting"] == true);
        let same_head = payload.is_some_and(|p| p["head_sha"] == s.head_sha.as_str());
        // A new episode: conflicting now, and not already recorded for this head. Cleared:
        // not conflicting now after a recorded conflict.
        if conflicting == was && (!conflicting || same_head) {
            return Ok(false);
        }
        let number = s.number;
        let at = self
            .store
            .task_prs(&[task.id])
            .await?
            .iter()
            .find(|p| p.number == Some(number) && p.repo.eq_ignore_ascii_case(&s.repo))
            .map(place)
            .unwrap_or_default();
        let base = defuse(&crate::delivery::engine::restack::shell_word(&s.base_ref));
        let current_pr = self
            .store
            .task_prs(&[task.id])
            .await?
            .into_iter()
            .find(|pr| pr.number == Some(number) && pr.repo.eq_ignore_ascii_case(&s.repo));
        let stack_parent = if let Some(current) = current_pr {
            let in_task = self
                .store
                .task_prs(&[task.id])
                .await?
                .into_iter()
                .find(|pr| {
                    pr.state == PrState::Open
                        && pr.repo.eq_ignore_ascii_case(&s.repo)
                        && pr.number != Some(number)
                        && pr.head_ref.as_deref() == Some(s.base_ref.as_str())
                });
            if let Some(parent) = in_task {
                Some(parent)
            } else if let Some((parent_task, parent_number)) = current.stacked_on {
                self.store
                    .task_prs(&[parent_task])
                    .await?
                    .into_iter()
                    .find(|pr| {
                        pr.number == Some(parent_number)
                            && pr.repo.eq_ignore_ascii_case(&s.repo)
                            && pr.state == PrState::Open
                    })
            } else {
                None
            }
        } else {
            None
        };
        let now = self.clock.now();
        self.store
            .append_task_event(&TaskEvent {
                id: Uuid::now_v7(),
                task_id: task.id,
                at: now,
                actor: Actor::Human,
                kind: TaskEventKind::PrConflict,
                note: Some(if conflicting {
                    format!("PR #{number}{at} conflicts with {base}")
                } else {
                    format!("PR #{number}{at} no longer conflicts with {base}")
                }),
                payload: Some(serde_json::json!({
                    "conflicting": conflicting,
                    "head_sha": s.head_sha,
                    "number": number,
                    "repo": s.repo,
                    "base": s.base_ref,
                })),
            })
            .await?;
        if !conflicting {
            self.notifier()
                .changed(task, TaskEventKind::PrConflict)
                .await;
            return Ok(false);
        }
        let restack_event = if let Some(parent) = stack_parent.as_ref() {
            events
                .iter()
                .rev()
                .find(|event| {
                    event.kind == TaskEventKind::Restack
                        && event.payload.as_ref().is_some_and(|payload| {
                            payload["child_number"] == number
                                && payload["parent_ref"]
                                    == parent.head_ref.as_deref().unwrap_or_default()
                        })
                })
                .cloned()
        } else {
            None
        };
        let restack_suppresses_episode = restack_event.as_ref().is_some_and(|restack| {
            let same_parent_tip = restack.payload.as_ref().is_some_and(|payload| {
                payload["new_parent_tip"]
                    == stack_parent
                        .as_ref()
                        .and_then(|parent| parent.head_sha.as_deref())
                        .unwrap_or_default()
            });
            let restack_after_last_conflict = last.as_ref().is_none_or(|conflict| {
                let restack_position = events.iter().position(|event| event.id == restack.id);
                let conflict_position = events.iter().position(|event| event.id == conflict.id);
                matches!((restack_position, conflict_position), (Some(restack), Some(conflict)) if restack > conflict)
            });
            same_parent_tip && restack_after_last_conflict
        });
        if restack_suppresses_episode {
            self.notifier()
                .changed(task, TaskEventKind::PrConflict)
                .await;
            return Ok(true);
        }
        // While the engine owns `conflict_note` the episode is recorded but the note and the
        // wake are the engine's.
        if !may_note {
            self.notifier()
                .changed(task, TaskEventKind::PrConflict)
                .await;
            return Ok(false);
        }
        let short = &s.head_sha[..s.head_sha.len().min(7)];
        let (subject, body) = if let Some(parent) = stack_parent {
            let parent_number = parent.number.unwrap_or_default();
            let raw_parent_ref = parent.head_ref.unwrap_or_else(|| s.base_ref.clone());
            let parent_ref = defuse(&crate::delivery::engine::restack::shell_word(
                &raw_parent_ref,
            ));
            let command = defuse(&crate::delivery::engine::restack::restack_command(
                &s.head_ref,
                &[s.head_ref.as_str()],
            ));
            let parent_tip = restack_event
                .as_ref()
                .and_then(|event| event.payload.as_ref())
                .and_then(|payload| payload["old_parent_tip"].as_str())
                .map(str::to_string)
                .unwrap_or_else(|| parent.head_sha.unwrap_or_else(|| "<old-parent-tip>".into()));
            let onto = defuse(&format!(
                "{} {}",
                crate::delivery::engine::restack::shell_word(&format!("origin/{raw_parent_ref}")),
                crate::delivery::engine::restack::shell_word(&parent_tip)
            ));
            (
                format!("PR #{number} conflicts with parent PR #{parent_number}"),
                format!(
                    "Your PR #{number} ({} of {}) conflicts with its parent `{parent_ref}` \
                     (#{parent_number}). It is stacked: restack, do not rebase onto main. \
                     Run {command}, or `git rebase --onto {onto}`, \
                     then `git push --force-with-lease`. Your parent PR is still \
                     open; never rebase this branch onto `main` until it merges. CI does not run \
                     checks on a conflicting PR, and Axle does not auto-complete it.",
                    current_pr_position(self, task.id, &s.repo, number).await?,
                    current_pr_count(self, task.id).await?,
                ),
            )
        } else {
            (
                format!("PR #{number} conflicts with {base}"),
                format!(
                    "Your PR #{number} conflicts with `{base}` at `{short}`; rebase onto it (never \
                     merge `{base}` in), then push. CI does not run its checks on a conflicting \
                     PR, and Axle does not auto-complete it."
                ),
            )
        };
        let note = self.system_note(task, subject, body, true);
        let note = self.store.insert_message(&note, None).await?;
        self.notifier().message_created(&note).await;
        self.notifier()
            .changed(task, TaskEventKind::PrConflict)
            .await;
        self.wake_for_github(task, WakeTrigger::PrConflict).await;
        Ok(true)
    }
}

async fn current_pr_position(
    service: &DeliveryService,
    task: crate::domain::TaskId,
    repo: &str,
    number: i64,
) -> Result<u32, DeliveryError> {
    Ok(service
        .store
        .task_prs(&[task])
        .await?
        .into_iter()
        .find(|pr| pr.number == Some(number) && pr.repo.eq_ignore_ascii_case(repo))
        .map_or(1, |pr| pr.position))
}

async fn current_pr_count(
    service: &DeliveryService,
    task: crate::domain::TaskId,
) -> Result<u32, DeliveryError> {
    Ok(service
        .store
        .task_prs(&[task])
        .await?
        .first()
        .map_or(1, |pr| pr.of))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_dirty_is_a_conflict_and_unknown_says_nothing() {
        assert_eq!(conflict_word(Some("dirty")), Some(true));
        assert_eq!(conflict_word(Some("clean")), Some(false));
        assert_eq!(conflict_word(Some("behind")), Some(false));
        assert_eq!(conflict_word(Some("unknown")), None);
        assert_eq!(conflict_word(None), None);
    }
}
