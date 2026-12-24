//! The one pick order autonomy hands out work in (pick up, chain, Wake now), and why each
//! pick was made. Pure: the service reads the facts and passes them in.
//!
//! 1. Finish before start: the session's own work (fixes on its open PRs, its claimed tasks)
//!    before any new task.
//! 2. Unblockers: tasks others wait on (a `blocked-by` target, a parent's remaining child),
//!    the most waiting first.
//! 3. Priority: urgent, high, normal, low.
//! 4. Manual rank (`Task::rank`, set in the board's Queue view): ranked tasks first, lowest
//!    rank first (`service::rank`).
//! 5. Oldest first (then by id, so the order is total).

use std::cmp::Reverse;

use crate::domain::{Priority, Task};

/// One piece of work as the pick order sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct Pick {
    pub task: Task,
    /// The session's own work (rule 1), not a new task.
    pub own: bool,
    /// How many tasks wait on it (rule 2).
    pub unblocks: u32,
    /// The owner's manual rank (rule 4, `Task::rank`); `None` is unranked.
    pub rank: Option<String>,
}

impl Pick {
    /// A new task, with the owner's rank if it has one.
    pub fn open(task: Task, unblocks: u32) -> Self {
        Self {
            rank: task.rank.clone(),
            task,
            own: false,
            unblocks,
        }
    }

    /// Why it comes where it does: the first rule that sets it apart.
    pub fn reason(&self) -> String {
        if self.own {
            return "finishes its own work first".into();
        }
        if self.unblocks > 0 {
            return format!(
                "unblocks {} task{}",
                self.unblocks,
                if self.unblocks == 1 { "" } else { "s" }
            );
        }
        match self.task.priority {
            Priority::Urgent => return "urgent priority".into(),
            Priority::High => return "high priority".into(),
            _ => {}
        }
        if self.rank.is_some() {
            return "ranked by hand".into();
        }
        "oldest open".into()
    }
}

/// Sorts `picks` into the pick order (see the module docs).
pub fn order(picks: &mut [Pick]) {
    picks.sort_by(|a, b| {
        let key = |p: &Pick| {
            (
                !p.own,
                Reverse(p.unblocks),
                Reverse(p.task.priority.rank()),
                p.rank.is_none(),
                p.rank.clone(),
                p.task.created_at,
                p.task.id,
            )
        };
        key(a).cmp(&key(b))
    });
}

/// The pick order's rules up to priority (own work, unblockers, priority): fit reorders
/// only picks equal on these.
pub fn tier(p: &Pick) -> (bool, Reverse<u32>, Reverse<i64>) {
    (!p.own, Reverse(p.unblocks), Reverse(p.task.priority.rank()))
}

/// Sorts `(pick, aged fit score, pick-order index)` triples: [`tier`] first, then higher fit,
/// then the pick order.
pub fn fit_order(ranked: &mut [(Pick, u8, usize)]) {
    ranked.sort_by(|a, b| {
        tier(&a.0)
            .cmp(&tier(&b.0))
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::autonomy::text::tests::task;
    use time::Duration;

    fn at(title: &str, minutes: i64, priority: Priority) -> Task {
        let mut t = task(title);
        t.id = crate::domain::TaskId::new();
        t.created_at += Duration::minutes(minutes);
        t.priority = priority;
        t
    }

    fn titles(picks: &[Pick]) -> Vec<&str> {
        picks.iter().map(|p| p.task.title.as_str()).collect()
    }

    #[test]
    fn fit_orders_only_within_a_priority() {
        // Pick order (index) puts the poor-fit normal task first; fit still outranks it
        // within normal, and the high-priority task beats both whatever its fit.
        let mut ranked = vec![
            (
                Pick::open(at("normal poor fit", 0, Priority::Normal), 0),
                20,
                0,
            ),
            (
                Pick::open(at("normal good fit", 1, Priority::Normal), 0),
                100,
                1,
            ),
            (Pick::open(at("high poor fit", 2, Priority::High), 0), 10, 2),
        ];
        fit_order(&mut ranked);
        let titles: Vec<&str> = ranked.iter().map(|r| r.0.task.title.as_str()).collect();
        assert_eq!(
            titles,
            ["high poor fit", "normal good fit", "normal poor fit"]
        );
    }

    #[test]
    fn own_work_comes_before_any_new_task() {
        let mut picks = vec![
            Pick::open(at("urgent blocker", 0, Priority::Urgent), 5),
            Pick {
                own: true,
                ..Pick::open(at("mine", 10, Priority::Low), 0)
            },
        ];
        order(&mut picks);
        assert_eq!(titles(&picks), ["mine", "urgent blocker"]);
        assert_eq!(picks[0].reason(), "finishes its own work first");
    }

    #[test]
    fn unblockers_before_priority_the_most_waiting_first() {
        let mut picks = vec![
            Pick::open(at("urgent", 0, Priority::Urgent), 0),
            Pick::open(at("unblocks one", 1, Priority::Low), 1),
            Pick::open(at("unblocks three", 2, Priority::Normal), 3),
        ];
        order(&mut picks);
        assert_eq!(titles(&picks), ["unblocks three", "unblocks one", "urgent"]);
        assert_eq!(picks[0].reason(), "unblocks 3 tasks");
        assert_eq!(picks[1].reason(), "unblocks 1 task");
        assert_eq!(picks[2].reason(), "urgent priority");
    }

    #[test]
    fn priority_urgent_high_normal_low() {
        let mut picks = vec![
            Pick::open(at("low", 0, Priority::Low), 0),
            Pick::open(at("normal", 1, Priority::Normal), 0),
            Pick::open(at("high", 2, Priority::High), 0),
            Pick::open(at("urgent", 3, Priority::Urgent), 0),
        ];
        order(&mut picks);
        assert_eq!(titles(&picks), ["urgent", "high", "normal", "low"]);
        assert_eq!(picks[1].reason(), "high priority");
        assert_eq!(picks[2].reason(), "oldest open");
    }

    #[test]
    fn manual_rank_when_set_before_unranked() {
        let mut picks = vec![
            Pick::open(at("unranked", 0, Priority::Normal), 0),
            Pick {
                rank: Some("b".into()),
                ..Pick::open(at("rank b", 1, Priority::Normal), 0)
            },
            Pick {
                rank: Some("a".into()),
                ..Pick::open(at("rank a", 2, Priority::Normal), 0)
            },
        ];
        order(&mut picks);
        assert_eq!(titles(&picks), ["rank a", "rank b", "unranked"]);
        assert_eq!(picks[0].reason(), "ranked by hand");
        // `Pick::open` takes the rank from the task row.
        let mut t = at("from row", 3, Priority::Normal);
        t.rank = Some("0V".into());
        assert_eq!(Pick::open(t, 0).rank.as_deref(), Some("0V"));
    }

    #[test]
    fn ties_go_to_the_oldest_then_the_id() {
        let mut picks = vec![
            Pick::open(at("newer", 5, Priority::Normal), 2),
            Pick::open(at("older", 0, Priority::Normal), 2),
        ];
        order(&mut picks);
        assert_eq!(titles(&picks), ["older", "newer"]);
        let same = at("a", 0, Priority::Normal);
        let mut twin = same.clone();
        twin.id = crate::domain::TaskId::new();
        twin.title = "b".into();
        let (first, second) = if same.id < twin.id {
            ("a", "b")
        } else {
            ("b", "a")
        };
        let mut picks = vec![Pick::open(twin, 0), Pick::open(same, 0)];
        order(&mut picks);
        assert_eq!(titles(&picks), [first, second]);
    }
}
