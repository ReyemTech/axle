//! Thread notes for what auto-merge does on its own (`delivery.auto_merge`): a branch it asked
//! GitHub to update, GitHub's auto-merge it turned on, and a refusal the task's owner has to
//! act on (a conflict, the merge token's rights). Each is said once per head; the callers'
//! guarded marks (`Store::mark_auto_merge`) decide that.

use super::{DeliveryError, DeliveryService};
use crate::domain::{Task, TaskEventKind, WakeTrigger};

impl DeliveryService {
    /// Posts `subject` and `body` to `task`'s thread as a system note (`high`: high
    /// importance), and with `wake` wakes the task's owner as other delivery notes do.
    pub async fn auto_merge_note(
        &self,
        task: &Task,
        subject: String,
        body: String,
        high: bool,
        wake: Option<WakeTrigger>,
    ) -> Result<(), DeliveryError> {
        let note = self.system_note(task, subject, body, high);
        let note = self.store.insert_message(&note, None).await?;
        self.notifier().message_created(&note).await;
        self.notifier()
            .changed(task, TaskEventKind::AutoMergeFailed)
            .await;
        if let Some(trigger) = wake {
            self.wake_for_github(task, trigger).await;
        }
        Ok(())
    }
}
