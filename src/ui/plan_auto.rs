//! What the owner sees of a plan's automatic approval (`work.plan_auto_approve`): the
//! countdown and its absolute deadline with **Stop**, overdue and retry state, or why the plan
//! stays manual. One view for the board's cards (both densities), the task page's plan panel
//! and Needs you (`templates/components/plan_auto.html`).

use std::collections::HashMap;

use time::{Duration, OffsetDateTime};

use crate::domain::{MessageId, TaskId};
use crate::service::tasks::{PlanAutoView, plan_auto_utc};
use crate::store::StoreResult;

/// A pending decision past its deadline by more than this reads as overdue.
const OVERDUE: Duration = Duration::minutes(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoChip {
    pub task: String,
    /// The plan message the Stop names.
    pub plan: String,
    /// Still pending: show **Stop**.
    pub pending: bool,
    /// The chip's words.
    pub text: String,
    /// The deadline, absolute (UTC), and as ISO for `<time>`.
    pub at: String,
    pub at_iso: String,
    /// Reasons it stays manual, or the retry line.
    pub detail: Vec<String>,
}

impl AutoChip {
    pub fn of(task: TaskId, plan: MessageId, view: &PlanAutoView, now: OffsetDateTime) -> Self {
        let mut chip = AutoChip {
            task: task.to_string(),
            plan: plan.to_string(),
            pending: false,
            text: String::new(),
            at: String::new(),
            at_iso: String::new(),
            detail: Vec::new(),
        };
        match view {
            PlanAutoView::Pending { due, retry_at, why } => {
                chip.pending = true;
                chip.at = plan_auto_utc(*due);
                chip.at_iso = due
                    .format(&time::format_description::well_known::Rfc3339)
                    .unwrap_or_default();
                chip.text = if now < *due {
                    let minutes = (*due - now).whole_seconds().max(0).div_euclid(60)
                        + i64::from((*due - now).whole_seconds() % 60 != 0);
                    format!("Auto-approves in {} min", minutes.max(1))
                } else if now - *due < OVERDUE {
                    "Auto-approval due".into()
                } else {
                    "Auto-approval overdue".into()
                };
                if !why.is_empty() {
                    chip.detail.push(format!("{why}."));
                }
                if let Some(r) = retry_at {
                    chip.detail.push(format!(
                        "The last attempt failed; next try at {}.",
                        plan_auto_utc(*r)
                    ));
                }
            }
            PlanAutoView::Stopped => {
                chip.text = "Auto-approval stopped".into();
                chip.detail
                    .push("You stopped it. Review this plan manually.".into());
            }
            PlanAutoView::Manual(reasons) => {
                chip.text = "Needs manual review".into();
                chip.detail.clone_from(reasons);
            }
        }
        chip
    }

    /// The chip's tip: the deadline and any detail.
    pub fn tip(&self) -> String {
        let mut words = Vec::new();
        if self.pending {
            words.push(format!(
                "Axle approves this plan at {} unless you stop it.",
                self.at
            ));
        }
        words.extend(self.detail.iter().cloned());
        words.join(" ")
    }
}

/// The chips of the tasks among `tasks` whose latest submission recorded an automatic
/// approval state, by task.
pub async fn chips(
    store: &dyn crate::store::Store,
    tasks: &[TaskId],
    now: OffsetDateTime,
) -> StoreResult<HashMap<TaskId, AutoChip>> {
    Ok(crate::service::tasks::plan_auto_views(store, tasks)
        .await?
        .into_iter()
        .map(|(task, (plan, view))| (task, AutoChip::of(task, plan, &view, now)))
        .collect())
}

/// [`chips`] from each task's latest `plan_submitted` event, already read.
pub async fn chips_of<'a>(
    store: &dyn crate::store::Store,
    events: impl IntoIterator<Item = &'a crate::domain::TaskEvent>,
    now: OffsetDateTime,
) -> StoreResult<HashMap<TaskId, AutoChip>> {
    Ok(crate::service::tasks::plan_auto_views_of(store, events)
        .await?
        .into_iter()
        .map(|(task, (plan, view))| (task, AutoChip::of(task, plan, &view, now)))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn pending_rounds_up_then_goes_due_and_overdue() {
        let due = datetime!(2026-12-28 10:15 UTC);
        let (t, p) = (TaskId::new(), MessageId::new());
        let view = PlanAutoView::Pending {
            due,
            retry_at: None,
            why: String::new(),
        };
        let at = |now| AutoChip::of(t, p, &view, now).text;
        assert_eq!(at(due - Duration::minutes(15)), "Auto-approves in 15 min");
        assert_eq!(at(due - Duration::seconds(61)), "Auto-approves in 2 min");
        assert_eq!(at(due - Duration::seconds(1)), "Auto-approves in 1 min");
        assert_eq!(at(due), "Auto-approval due");
        assert_eq!(at(due + Duration::seconds(59)), "Auto-approval due");
        assert_eq!(at(due + Duration::minutes(1)), "Auto-approval overdue");
        let chip = AutoChip::of(t, p, &view, due);
        assert_eq!(chip.at, "2026-12-28 10:15 UTC");
        assert!(chip.pending);
    }
}
