//! Stage rules: where a completed task goes, a parent's stage, and the board column.

use crate::domain::{DeliveryStage, TaskStatus};

/// SQL for the rank of the stage in column `$col` (`DeliveryStage::rank`; `0` for no stage),
/// as a literal for `concat!`.
macro_rules! stage_rank_sql {
    ($col:literal) => {
        concat!(
            "CASE ",
            $col,
            " WHEN 'in_pr' THEN 1 WHEN 'merged' THEN 2 WHEN 'released' THEN 3 \
             WHEN 'deployed' THEN 4 ELSE 0 END"
        )
    };
}
pub(crate) use stage_rank_sql;

/// SQL for the rank of a dependency's `until` in column (or bound parameter) `$col`
/// (`DependUntil::rank`), a `NULL` reading as `merged`; as a literal for `concat!`.
macro_rules! until_rank_sql {
    ($col:literal) => {
        concat!(
            "CASE COALESCE(",
            $col,
            ", 'merged') WHEN 'released' THEN 3 WHEN 'deployed' THEN 4 WHEN 'done' THEN 5 \
             ELSE 2 END"
        )
    };
}
pub(crate) use until_rank_sql;

/// SQL for a stage's rank (`0` for no stage), shared by both stores' forward-only guards.
pub const STAGE_RANK_SQL: &str = stage_rank_sql!("delivery_stage");

/// The final enabled stage, where a delivering task becomes `done`.
pub fn last_enabled(enabled: &[DeliveryStage]) -> Option<DeliveryStage> {
    enabled.iter().copied().max()
}

/// Where `task_complete` sends a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionTarget {
    Done,
    Delivering(DeliveryStage),
}

/// What the parent rule needs to know about one child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChildState {
    pub status: TaskStatus,
    pub stage: Option<DeliveryStage>,
}

/// The `task_complete` decision, with the parent rule: a task with a PR delivers at its
/// furthest stage (at least `in_pr`) until that reaches the last enabled stage. A parent with
/// any `delivering` child delivers at the minimum over itself and those children, whatever
/// its own project's stages (a child in another project may run past them, and a parent
/// is `done` only once every non-cancelled child is); this is `recompute_parent`'s rule.
pub fn completion_target(
    enabled: &[DeliveryStage],
    own: Option<DeliveryStage>,
    has_pr: bool,
    children: &[ChildState],
) -> CompletionTarget {
    let last = last_enabled(enabled);
    let own = has_pr.then(|| own.map_or(DeliveryStage::InPr, |s| s.max(DeliveryStage::InPr)));
    let child_delivering = children.iter().any(|c| c.status == TaskStatus::Delivering);
    if child_delivering && let Some(m) = parent_stage(own, children) {
        return CompletionTarget::Delivering(m);
    }
    match (own, last) {
        (Some(o), Some(l)) if o < l => CompletionTarget::Delivering(o),
        _ => CompletionTarget::Done,
    }
}

/// A parent's stage: the minimum over its own and its delivering children's stages; `None`
/// when nothing delivers. A delivering child without a stage counts as `in_pr`, so a bad
/// row holds the parent back rather than finishing it.
pub fn parent_stage(own: Option<DeliveryStage>, children: &[ChildState]) -> Option<DeliveryStage> {
    let delivering = children
        .iter()
        .filter(|c| c.status == TaskStatus::Delivering)
        .map(|c| c.stage.unwrap_or(DeliveryStage::InPr));
    own.into_iter().chain(delivering).min()
}

/// The board column for a delivering task: the greatest enabled stage it has reached, or
/// the first enabled stage and `true` ("waiting for") when it has reached none. `None` when
/// no stages are enabled.
pub fn column(
    enabled: &[DeliveryStage],
    furthest: Option<DeliveryStage>,
) -> Option<(DeliveryStage, bool)> {
    let reached = enabled
        .iter()
        .copied()
        .filter(|s| Some(*s) <= furthest)
        .max();
    match reached {
        Some(stage) => Some((stage, false)),
        None => enabled.iter().copied().min().map(|first| (first, true)),
    }
}

/// The stage a task's own actions (Advance stage, its implied stages, Unlink PR) start from.
/// A task with its own PR acts from that PR's furthest stage (`own`, the greatest of its
/// `task_stages`), never from the stage it shows: a delivering parent shows the minimum over
/// its children, which can be ahead of or behind its own PR. Only a task without a PR acts
/// from the shown stage (`shown`, `tasks.delivery_stage`), as a parent without one has
/// nothing else. The board and the timeline still show `shown`.
pub fn acting_stage(
    has_pr: bool,
    own: Option<DeliveryStage>,
    shown: Option<DeliveryStage>,
) -> Option<DeliveryStage> {
    if has_pr { own } else { shown }
}

/// The stage **Advance stage** moves to: the first enabled stage past `furthest`.
pub fn next_enabled_after(
    enabled: &[DeliveryStage],
    furthest: Option<DeliveryStage>,
) -> Option<DeliveryStage> {
    enabled
        .iter()
        .copied()
        .filter(|s| Some(*s) > furthest)
        .min()
}

/// The stages skipped by a move from `from` to `to` (strictly between, in order), recorded
/// as `implied` on the timeline.
pub fn implied_between(from: Option<DeliveryStage>, to: DeliveryStage) -> Vec<DeliveryStage> {
    DeliveryStage::ALL
        .into_iter()
        .filter(|s| Some(*s) > from && *s < to)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::DeliveryStage::*;

    #[test]
    fn acting_stage_is_own_with_a_pr() {
        // A parent shown at its child's Merged whose own PR is In PR acts from In PR.
        assert_eq!(acting_stage(true, Some(InPr), Some(Merged)), Some(InPr));
        // Its own PR ahead of the shown minimum: still its own.
        assert_eq!(
            acting_stage(true, Some(Released), Some(InPr)),
            Some(Released)
        );
        // No PR of its own: the shown stage is all it has.
        assert_eq!(acting_stage(false, None, Some(Merged)), Some(Merged));
        assert_eq!(
            acting_stage(false, Some(Released), Some(Merged)),
            Some(Merged)
        );
    }

    fn delivering(stage: DeliveryStage) -> ChildState {
        ChildState {
            status: TaskStatus::Delivering,
            stage: Some(stage),
        }
    }

    fn closed(status: TaskStatus) -> ChildState {
        ChildState {
            status,
            stage: None,
        }
    }

    #[test]
    fn completion_table() {
        assert_eq!(
            completion_target(&[], None, true, &[]),
            CompletionTarget::Done
        );
        assert_eq!(
            completion_target(&[Merged], None, false, &[]),
            CompletionTarget::Done
        );
        assert_eq!(
            completion_target(&[InPr, Merged], None, true, &[]),
            CompletionTarget::Delivering(InPr)
        );
        assert_eq!(
            completion_target(&[InPr, Merged], Some(Merged), true, &[]),
            CompletionTarget::Done
        );
        assert_eq!(
            completion_target(&[Released], Some(InPr), true, &[]),
            CompletionTarget::Delivering(InPr)
        );
    }

    #[test]
    fn parent_minimum() {
        let children = [
            delivering(Released),
            delivering(Merged),
            closed(TaskStatus::Done),
            closed(TaskStatus::Cancelled),
        ];
        let all = DeliveryStage::ALL;
        assert_eq!(
            completion_target(&all, None, false, &children),
            CompletionTarget::Delivering(Merged)
        );
        assert_eq!(parent_stage(None, &children), Some(Merged));
        assert_eq!(parent_stage(Some(InPr), &children), Some(InPr));

        let finished = [closed(TaskStatus::Done), closed(TaskStatus::Cancelled)];
        assert_eq!(
            completion_target(&all, None, false, &finished),
            CompletionTarget::Done
        );
        assert_eq!(parent_stage(None, &finished), None);
    }

    #[test]
    fn delivering_child_holds_the_parent() {
        // A child in another project is past this project's last stage but still delivering.
        let children = [delivering(Released), closed(TaskStatus::Done)];
        assert_eq!(
            completion_target(&[InPr, Merged], None, false, &children),
            CompletionTarget::Delivering(Released)
        );
        assert_eq!(
            completion_target(&[InPr, Merged], Some(Merged), true, &children),
            CompletionTarget::Delivering(Merged)
        );
        // The parent's project has no stages: it still waits for its delivering child.
        assert_eq!(
            completion_target(&[], None, false, &children),
            CompletionTarget::Delivering(Released)
        );
        assert_eq!(
            completion_target(&[], Some(InPr), true, &[delivering(Merged)]),
            CompletionTarget::Delivering(InPr)
        );
        // No child delivering: the parent's own PR decides, as for any task.
        let finished = [closed(TaskStatus::Done)];
        assert_eq!(
            completion_target(&[InPr, Merged], Some(InPr), true, &finished),
            CompletionTarget::Delivering(InPr)
        );
        assert_eq!(
            completion_target(&[InPr, Merged], Some(Merged), true, &finished),
            CompletionTarget::Done
        );
    }

    #[test]
    fn column_cases() {
        assert_eq!(
            column(&[Released, Deployed], Some(Merged)),
            Some((Released, true))
        );
        assert_eq!(
            column(&[InPr, Deployed], Some(Released)),
            Some((InPr, false))
        );
        assert_eq!(
            column(&[InPr, Deployed], Some(Deployed)),
            Some((Deployed, false))
        );
        assert_eq!(column(&[Merged], None), Some((Merged, true)));
        assert_eq!(column(&[], Some(Merged)), None);
    }

    #[test]
    fn next_and_implied() {
        assert_eq!(
            next_enabled_after(&[InPr, Deployed], Some(InPr)),
            Some(Deployed)
        );
        assert_eq!(
            implied_between(Some(InPr), Deployed),
            vec![Merged, Released]
        );
        assert_eq!(next_enabled_after(&[InPr, Deployed], None), Some(InPr));
        assert_eq!(next_enabled_after(&[InPr, Deployed], Some(Deployed)), None);
        assert_eq!(implied_between(None, Merged), vec![InPr]);
        assert!(implied_between(Some(Merged), Released).is_empty());
        assert_eq!(last_enabled(&[Released, InPr]), Some(Released));
        assert_eq!(last_enabled(&[]), None);
    }

    #[test]
    fn rank_sql_matches_rank() {
        for stage in DeliveryStage::ALL {
            let arm = format!("WHEN '{stage}' THEN {}", stage.rank());
            assert!(STAGE_RANK_SQL.contains(&arm), "{arm}");
        }
    }

    #[test]
    fn until_rank_sql_matches_rank() {
        use crate::domain::DependUntil;
        let sql = until_rank_sql!("x");
        for until in DependUntil::ALL {
            if until == DependUntil::Merged {
                assert!(sql.contains("ELSE 2 END"));
                continue;
            }
            let arm = format!("WHEN '{until}' THEN {}", until.rank());
            assert!(sql.contains(&arm), "{arm}");
        }
    }
}
