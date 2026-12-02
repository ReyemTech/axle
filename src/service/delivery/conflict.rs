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
    ) -> Result<bool, DeliveryError> {
        if s.state != PrState::Open
            || !matches!(task.status, TaskStatus::Claimed | TaskStatus::Delivering)
        {
            return Ok(false);
        }
        let Some(conflicting) = conflict_word(s.mergeable.as_deref()) else {
            return Ok(false);
        };
        let last = self
            .store
            .task_events(task.id)
            .await?
            .into_iter()
            .rev()
            // This PR's episode only: in a stack, each open PR conflicts on its own.
            .find(|e| {
                e.kind == TaskEventKind::PrConflict
                    && e.payload
                        .as_ref()
                        .is_some_and(|p| p["number"].as_i64() == Some(s.number))
            });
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
            .find(|p| p.number == Some(number))
            .map(place)
            .unwrap_or_default();
        let base = defuse(&s.base_ref.replace('`', ""));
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
        let short = &s.head_sha[..s.head_sha.len().min(7)];
        let note = self.system_note(
            task,
            format!("PR #{number}{at} conflicts with {base}"),
            format!(
                "Your PR #{number}{at} conflicts with `{base}` at `{short}`; rebase onto it (never \
                 merge `{base}` in), then push. CI does not run its checks on a conflicting \
                 PR, and Axle does not auto-complete it."
            ),
            true,
        );
        let note = self.store.insert_message(&note, None).await?;
        self.notifier().message_created(&note).await;
        self.notifier()
            .changed(task, TaskEventKind::PrConflict)
            .await;
        self.wake_for_github(task, WakeTrigger::PrConflict).await;
        Ok(true)
    }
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
