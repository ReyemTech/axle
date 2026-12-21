//! `dequeue_note`: the PR was removed from its merge queue (the **dequeued** fact,
//! `PrSnapshot::dequeued`) → a note in the task's thread with the forge's reason and a wake,
//! once per removal (its key is the removal's forge id). Only while the task is `claimed` or
//! `delivering`, and only for a removal at the PR's current head made within
//! `DEQUEUE_NOTE_WINDOW`: a push after the removal means the owner already acted on it, and
//! an old removal seen for the first time (a PR linked later, an upgrade) is not news.

use super::{Action, ActionKind, Decision, RuleContext, RuleId, open_skip, pr_label, short};
use crate::delivery::engine::model::PrSnapshot;
use crate::domain::TaskStatus;
use crate::mcp::defuse;
use crate::store::{EngineMark, cap_chars};

/// How old a removal may be and still be noted.
pub const DEQUEUE_NOTE_WINDOW: time::Duration = time::Duration::hours(24);

/// Queue-removal events from a single failed merge group should be close together. A lower
/// PR's stale failure cannot explain a later follower invalidation after it was re-enqueued.
const STACK_FAILURE_CORRELATION_WINDOW: time::Duration = time::Duration::minutes(5);

pub struct DequeueNote;

fn same_repo(
    left: &crate::delivery::engine::model::ForgeRepo,
    right: &crate::delivery::engine::model::ForgeRepo,
) -> bool {
    left.forge == right.forge
        && left.host.eq_ignore_ascii_case(&right.host)
        && left.path.eq_ignore_ascii_case(&right.path)
}

/// The forge's reason in words: an `UPPER_SNAKE` code reads as lower-case words; free text
/// is kept as it is.
pub fn reason_words(reason: Option<&str>) -> String {
    match reason.map(str::trim).filter(|r| !r.is_empty()) {
        None => "no reason given".to_string(),
        Some(r)
            if r.chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_') =>
        {
            r.replace('_', " ").to_lowercase()
        }
        Some(r) => r.to_string(),
    }
}

/// The lower PR whose failed merge-group run made GitHub invalidate a stacked follower.
/// Only attribute a known stack-invalidation reason, and only to a lower member whose latest
/// removal explicitly says checks failed.
fn failed_lower_pr(
    s: &PrSnapshot,
    ctx: &RuleContext,
    removal: &crate::delivery::engine::merge_queue::QueueRemoval,
) -> Option<i64> {
    let reason = removal.reason.as_deref()?.trim().to_ascii_uppercase();
    if reason != "STACK_INVALIDATED" {
        return None;
    }
    let failed = |snapshot: &PrSnapshot| {
        snapshot.dequeued().is_some_and(|lower_removal| {
            let same_episode = lower_removal.at <= removal.at
                && removal.at - lower_removal.at <= STACK_FAILURE_CORRELATION_WINDOW;
            same_episode
                && lower_removal.reason.as_deref().is_some_and(|reason| {
                    matches!(
                        reason.trim().to_ascii_uppercase().as_str(),
                        "FAILED_CHECKS" | "CI_FAILURE"
                    )
                })
        })
    };
    // `ctx.stack` is the task's linked PRs, not necessarily a topological ordering: a task
    // can contain independent roots and forks. Walk actual branch ancestry instead of
    // treating every earlier item as a possible cause.
    let mut branch = s.change.target_branch.as_str();
    let mut child_number = s.change.number;
    for _ in 0..ctx.stack.len() {
        let mut candidates = ctx
            .stack
            .iter()
            .filter_map(|member| member.snapshot.as_ref())
            .filter(|candidate| {
                candidate.change.number != child_number
                    && same_repo(&candidate.repo, &s.repo)
                    && candidate.change.source_branch == branch
            });
        let Some(lower) = candidates.next() else {
            break;
        };
        // Duplicate source branches make the ancestry ambiguous; leave attribution to the
        // forge's explicit stack membership below.
        if candidates.next().is_some() {
            break;
        }
        if failed(lower) {
            return Some(lower.change.number);
        }
        child_number = lower.change.number;
        branch = &lower.change.target_branch;
    }
    let membership = s.stack.as_ref()?.membership.as_ref()?;
    let current = membership
        .members
        .iter()
        .position(|n| *n == s.change.number)?;
    membership.members[..current]
        .iter()
        .rev()
        .find_map(|number| {
            ctx.stack_members
                .iter()
                .find(|member| {
                    member.change.number == *number
                        && same_repo(&member.repo, &s.repo)
                        && failed(member)
                })
                .map(|_| *number)
        })
}

pub fn rule(s: &PrSnapshot, ctx: &RuleContext, now: time::OffsetDateTime) -> Decision {
    let skip = |reason: String| Decision::skip(RuleId::DEQUEUE_NOTE, reason);
    if let Some(reason) = open_skip(s, ctx) {
        return skip(reason);
    }
    let status = ctx.task.as_ref().map(|t| t.status);
    if !matches!(status, Some(TaskStatus::Claimed | TaskStatus::Delivering)) {
        return skip(format!(
            "task is {}; dequeues are noted only while it is claimed or delivering",
            status.map_or("unlinked", |s| s.as_str())
        ));
    }
    let head = s.change.head_sha.as_str();
    let Some(removed) = s.dequeued() else {
        return skip(match (s.merge_queue.as_ref(), s.queued()) {
            (None, _) => "merge-queue state was not read".to_string(),
            (Some(_), Some(e)) => format!("PR is in the merge queue (#{})", e.position),
            (Some(_), None) => "PR was not removed from a merge queue".to_string(),
        });
    };
    if let Some(at_head) = removed.head_sha.as_deref()
        && !at_head.eq_ignore_ascii_case(head)
    {
        return skip(format!(
            "removed from the merge queue at head {}; the head moved to {} since",
            short(at_head),
            short(head)
        ));
    }
    if now - removed.at > DEQUEUE_NOTE_WINDOW {
        return skip(format!(
            "removed from the merge queue at {}, more than {} hours ago",
            removed.at,
            DEQUEUE_NOTE_WINDOW.whole_hours()
        ));
    }
    let words = reason_words(removed.reason.as_deref());
    let failed_lower_pr = failed_lower_pr(s, ctx, removed);
    let failed_jobs = removed.failed_jobs.clone();
    let failed_test = removed
        .failed_test
        .as_deref()
        .map(|line| defuse(&cap_chars(line, 200)));
    let jobs = failed_jobs
        .iter()
        .map(|job| defuse(&cap_chars(job, 120)))
        .collect::<Vec<_>>()
        .join(", ");
    let job_detail = if jobs.is_empty() {
        String::new()
    } else {
        format!("; failed merge-group jobs: {jobs}")
    };
    let test_detail = failed_test
        .as_deref()
        .map(|line| format!("; first failed test/panic: {line}"))
        .unwrap_or_default();
    let attribution = failed_lower_pr
        .map(|number| format!("; lower PR #{number} failed merge-group checks"))
        .unwrap_or_default();
    let run_url = removed
        .run_url
        .as_deref()
        .map(|url| defuse(&cap_chars(url, 300)));
    let run_detail = run_url
        .as_deref()
        .map(|url| format!("; merge-group run: {url}"))
        .unwrap_or_default();
    Decision::Act(Action {
        rule: RuleId::DEQUEUE_NOTE,
        idempotency_key: format!("dequeue_note:{}@{}", pr_label(s), removed.id),
        reason: format!(
            "removed from the merge queue at head {}: {words}{job_detail}{test_detail}{run_detail}{attribution}",
            short(head)
        ),
        kind: ActionKind::NoteDequeued {
            reason: removed.reason.clone(),
            at: removed.at,
            failed_lower_pr,
            failed_jobs,
            failed_test,
            run_url,
        },
    })
}

impl crate::delivery::engine::registry::Rule for DequeueNote {
    fn id(&self) -> &'static str {
        RuleId::DEQUEUE_NOTE.as_str()
    }

    fn label(&self) -> &'static str {
        "Dequeue note"
    }

    fn needs(&self) -> crate::delivery::engine::model::FieldSet {
        use crate::delivery::engine::model::SnapField::*;
        crate::delivery::engine::model::FieldSet::of(&[
            State,
            Head,
            Base,
            Queue,
            QueueRemoval,
            Stack,
        ])
    }

    fn decide(
        &self,
        s: &PrSnapshot,
        marks: &[EngineMark],
        ctx: &RuleContext,
        now: time::OffsetDateTime,
    ) -> Decision {
        let d = rule(s, ctx, now);
        if let Decision::Act(_) = &d
            && let Some(head) = own_pause_dequeue(s, marks)
        {
            return Decision::skip(
                RuleId::DEQUEUE_NOTE,
                format!(
                    "Axle's auto-merge pause took the PR out of the merge queue at head {}",
                    short(&head)
                ),
            );
        }
        d
    }
}

/// The head of a removal that was Axle's own pause dequeue (paused still, or resumed
/// since), matched by head and time (`auto_merge::removal_is_own_dequeue`).
fn own_pause_dequeue(s: &PrSnapshot, marks: &[EngineMark]) -> Option<String> {
    let removed = s.dequeued()?;
    let head = removed
        .head_sha
        .as_deref()
        .unwrap_or(s.change.head_sha.as_str());
    super::auto_merge::removal_is_own_dequeue(removed, marks, head).then(|| head.to_string())
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;
    use crate::delivery::engine::decide::tests::{NOW, ctx};
    use crate::delivery::engine::merge_queue::{
        MergeQueueView, QueueEntry, QueueRemoval, QueueState,
    };
    use crate::delivery::engine::model::CrState;
    use crate::delivery::engine::review::tests::snapshot;

    fn removal(id: &str) -> QueueRemoval {
        QueueRemoval {
            id: id.into(),
            at: datetime!(2026-12-09 11:30 UTC),
            reason: Some("MERGE_CONFLICT".into()),
            head_sha: Some("aaaaaaaa1".into()),
            failed_jobs: vec![],
            failed_test: None,
            group_sha: None,
            run_url: None,
        }
    }

    fn dequeued(id: &str) -> PrSnapshot {
        let mut s = snapshot("aaaaaaaa1");
        s.merge_queue = Some(MergeQueueView {
            entry: None,
            removed: Some(removal(id)),
        });
        s
    }

    fn act(d: Decision) -> Action {
        match d {
            Decision::Act(a) => a,
            d => panic!("{d:?}"),
        }
    }

    #[test]
    fn axles_own_pause_dequeue_is_not_noted() {
        use crate::delivery::engine::decide::auto_merge::{
            DEQUEUED_AT, DEQUEUED_HEAD, PAUSE_MARK_RULE, PAUSED,
        };
        use crate::delivery::engine::registry::Rule as _;
        let s = dequeued("RFMQ_1");
        let c = ctx(TaskStatus::Delivering);
        let pause = |head: &str, paused: bool| EngineMark {
            key: crate::store::PrKey {
                forge: "github".into(),
                host: "github.com".into(),
                repo_path: "acme/web".into(),
                number: s.change.number,
            },
            head_sha: "any".into(),
            rule: PAUSE_MARK_RULE.into(),
            detail: serde_json::json!({
                PAUSED: paused,
                DEQUEUED_HEAD: head,
                DEQUEUED_AT: "2026-12-09T11:29:40Z",
            }),
            created_at: NOW,
        };
        for paused in [true, false] {
            match DequeueNote.decide(&s, &[pause("aaaaaaaa1", paused)], &c, NOW) {
                Decision::Skip { reason, .. } => assert!(reason.contains("pause"), "{reason}"),
                d => panic!("{d:?}"),
            }
        }
        // A pause that dequeued another head does not hide a removal at this one.
        act(DequeueNote.decide(&s, &[pause("bbbbbbbb2", true)], &c, NOW));
        act(DequeueNote.decide(&s, &[], &c, NOW));
    }

    #[test]
    fn a_later_removal_at_the_paused_head_is_noted() {
        use crate::delivery::engine::registry::Rule as _;
        // Pause dequeued #7 at aaaaaaa (11:29:40), Resume re-enqueued it, and GitHub then
        // removed it at the same head for a merge-group CI failure (11:55).
        let mut s = dequeued("RFMQ_2");
        {
            let r = s.merge_queue.as_mut().unwrap().removed.as_mut().unwrap();
            r.at = datetime!(2026-12-09 11:55 UTC);
            r.reason = Some("CI_FAILURE".into());
        }
        let c = ctx(TaskStatus::Delivering);
        let mark = EngineMark {
            key: crate::store::PrKey {
                forge: "github".into(),
                host: "github.com".into(),
                repo_path: "acme/web".into(),
                number: s.change.number,
            },
            head_sha: "any".into(),
            rule: super::super::auto_merge::PAUSE_MARK_RULE.into(),
            detail: serde_json::json!({
                "paused": false,
                "at": "2026-12-09T11:35:00Z",
                "dequeued_head": "aaaaaaaa1",
                "dequeued_at": "2026-12-09T11:29:40Z",
            }),
            created_at: NOW,
        };
        let a = act(DequeueNote.decide(&s, std::slice::from_ref(&mark), &c, NOW));
        assert!(a.reason.contains("ci failure"), "{}", a.reason);
        // A mark without the dequeue's time does not hide a removal either.
        let mut bare = mark;
        bare.detail.as_object_mut().unwrap().remove("dequeued_at");
        act(DequeueNote.decide(&s, &[bare], &c, NOW));
    }

    #[test]
    fn notes_a_dequeue_once_per_removal() {
        let c = ctx(TaskStatus::Delivering);
        let a = act(rule(&dequeued("RFMQ_1"), &c, NOW));
        assert_eq!(
            a.idempotency_key,
            "dequeue_note:github.com/acme/web#7@RFMQ_1"
        );
        assert_eq!(
            a.kind,
            ActionKind::NoteDequeued {
                reason: Some("MERGE_CONFLICT".into()),
                at: datetime!(2026-12-09 11:30 UTC),
                failed_lower_pr: None,
                failed_jobs: vec![],
                failed_test: None,
                run_url: None,
            }
        );
        assert!(a.reason.contains("merge conflict"), "{}", a.reason);
        // The same removal decided again: the same key (the ledger sends it once).
        assert_eq!(
            act(rule(&dequeued("RFMQ_1"), &c, NOW)).idempotency_key,
            a.idempotency_key
        );
        // A second dequeue after re-enqueueing has its own id, so its own note.
        assert_ne!(
            act(rule(&dequeued("RFMQ_2"), &c, NOW)).idempotency_key,
            a.idempotency_key
        );
        assert!(matches!(
            rule(&dequeued("RFMQ_1"), &ctx(TaskStatus::Claimed), NOW),
            Decision::Act(_)
        ));
    }

    #[test]
    fn skips_without_a_fresh_dequeue_at_this_head() {
        let c = ctx(TaskStatus::Delivering);
        let reason = |s: &PrSnapshot, c: &RuleContext, now| match rule(s, c, now) {
            Decision::Skip { reason, .. } => reason,
            d => panic!("{d:?}"),
        };
        assert_eq!(
            reason(&snapshot("aaaaaaaa1"), &c, NOW),
            "merge-queue state was not read"
        );
        let mut queued = dequeued("RFMQ_1");
        queued.merge_queue.as_mut().unwrap().entry = Some(QueueEntry {
            state: QueueState::Queued,
            position: 3,
            enqueued_at: None,
        });
        assert_eq!(reason(&queued, &c, NOW), "PR is in the merge queue (#3)");
        let mut never = dequeued("RFMQ_1");
        never.merge_queue.as_mut().unwrap().removed = None;
        assert_eq!(
            reason(&never, &c, NOW),
            "PR was not removed from a merge queue"
        );
        let mut pushed = dequeued("RFMQ_1");
        pushed.change.head_sha = "bbbbbbbb2".into();
        assert!(
            reason(&pushed, &c, NOW).contains("the head moved to bbbbbbb since"),
            "{}",
            reason(&pushed, &c, NOW)
        );
        let late = NOW + DEQUEUE_NOTE_WINDOW;
        assert!(reason(&dequeued("RFMQ_1"), &c, late).contains("more than 24 hours ago"));
        assert!(reason(&dequeued("RFMQ_1"), &ctx(TaskStatus::Blocked), NOW).contains("blocked"));
        let mut merged = dequeued("RFMQ_1");
        merged.change.state = CrState::Merged;
        assert_eq!(reason(&merged, &c, NOW), "PR is merged");
    }

    #[test]
    fn a_removal_without_its_head_is_noted() {
        let mut s = dequeued("RFMQ_1");
        s.merge_queue
            .as_mut()
            .unwrap()
            .removed
            .as_mut()
            .unwrap()
            .head_sha = None;
        assert!(matches!(
            rule(&s, &ctx(TaskStatus::Delivering), NOW),
            Decision::Act(_)
        ));
    }

    #[test]
    fn reason_words_read_codes_and_keep_text() {
        assert_eq!(reason_words(Some("CI_FAILURE")), "ci failure");
        assert_eq!(
            reason_words(Some("Required status check failed")),
            "Required status check failed"
        );
        assert_eq!(reason_words(Some("  ")), "no reason given");
        assert_eq!(reason_words(None), "no reason given");
    }

    #[test]
    fn stack_invalidated_names_the_nearest_lower_pr_with_failed_checks() {
        let mut lower = snapshot("bbbbbbbb2");
        lower.change.number = 6;
        lower.merge_queue = Some(MergeQueueView {
            entry: None,
            removed: Some(QueueRemoval {
                reason: Some("FAILED_CHECKS".into()),
                ..removal("lower-failure")
            }),
        });
        let mut current = dequeued("follower-invalidated");
        current.change.target_branch = "feat/thing".into();
        lower.change.source_branch = "feat/thing".into();
        let stack = [
            crate::delivery::engine::decide::StackMember {
                repo: "acme/web".into(),
                number: 7,
                snapshot: Some(current.clone()),
                marks: vec![],
                parents: vec![],
            },
            crate::delivery::engine::decide::StackMember {
                repo: "acme/web".into(),
                number: 6,
                snapshot: Some(lower),
                marks: vec![],
                parents: vec![],
            },
        ];
        let mut c = ctx(TaskStatus::Delivering);
        c.stack = &stack;
        current
            .merge_queue
            .as_mut()
            .unwrap()
            .removed
            .as_mut()
            .unwrap()
            .reason = Some("STACK_INVALIDATED".into());
        let a = act(rule(&current, &c, NOW));
        assert_eq!(
            a.kind,
            ActionKind::NoteDequeued {
                reason: Some("STACK_INVALIDATED".into()),
                at: datetime!(2026-12-09 11:30 UTC),
                failed_lower_pr: Some(6),
                failed_jobs: vec![],
                failed_test: None,
                run_url: None,
            }
        );
        assert!(a.reason.contains("lower PR #6 failed merge-group checks"));

        current
            .merge_queue
            .as_mut()
            .unwrap()
            .removed
            .as_mut()
            .unwrap()
            .reason = Some("BASE_BRANCH_UPDATED".into());
        let unrelated = act(rule(&current, &c, NOW));
        assert!(!unrelated.reason.contains("lower PR #6"));
        let ActionKind::NoteDequeued {
            failed_lower_pr, ..
        } = unrelated.kind
        else {
            panic!("{:?}", unrelated.kind);
        };
        assert_eq!(failed_lower_pr, None);
    }

    #[test]
    fn stack_invalidated_does_not_attribute_an_independent_same_repo_pr() {
        let mut unrelated = snapshot("bbbbbbbb2");
        unrelated.change.number = 6;
        unrelated.change.source_branch = "feat/unrelated".into();
        unrelated.merge_queue = Some(MergeQueueView {
            entry: None,
            removed: Some(QueueRemoval {
                reason: Some("FAILED_CHECKS".into()),
                ..removal("independent-failure")
            }),
        });
        let mut current = dequeued("follower-invalidated");
        current.change.target_branch = "main".into();
        let stack = [
            crate::delivery::engine::decide::StackMember {
                repo: "acme/web".into(),
                number: current.change.number,
                snapshot: Some(current.clone()),
                marks: vec![],
                parents: vec![],
            },
            crate::delivery::engine::decide::StackMember {
                repo: "acme/web".into(),
                number: unrelated.change.number,
                snapshot: Some(unrelated),
                marks: vec![],
                parents: vec![],
            },
        ];
        let mut c = ctx(TaskStatus::Delivering);
        c.stack = &stack;
        assert_eq!(
            failed_lower_pr(&current, &c, current.dequeued().unwrap()),
            None
        );
    }

    #[test]
    fn stack_invalidated_does_not_attribute_a_later_or_stale_lower_failure() {
        let mut lower = snapshot("bbbbbbbb2");
        lower.change.number = 6;
        lower.change.source_branch = "feat/thing".into();
        lower.merge_queue = Some(MergeQueueView {
            entry: None,
            removed: Some(QueueRemoval {
                reason: Some("FAILED_CHECKS".into()),
                ..removal("lower-failure")
            }),
        });
        let mut current = dequeued("follower-invalidated");
        current.change.target_branch = "feat/thing".into();
        current
            .merge_queue
            .as_mut()
            .unwrap()
            .removed
            .as_mut()
            .unwrap()
            .reason = Some("STACK_INVALIDATED".into());
        let follower_removal = current.dequeued().unwrap().at;
        for lower_removal_at in [
            // This failure happened after the follower was already invalidated.
            follower_removal + time::Duration::hours(2),
            // A failure from a previous queue attempt is too old to establish causality.
            follower_removal - STACK_FAILURE_CORRELATION_WINDOW - time::Duration::seconds(1),
        ] {
            lower
                .merge_queue
                .as_mut()
                .unwrap()
                .removed
                .as_mut()
                .unwrap()
                .at = lower_removal_at;
            let stack = [
                crate::delivery::engine::decide::StackMember {
                    repo: "acme/web".into(),
                    number: current.change.number,
                    snapshot: Some(current.clone()),
                    marks: vec![],
                    parents: vec![],
                },
                crate::delivery::engine::decide::StackMember {
                    repo: "acme/web".into(),
                    number: lower.change.number,
                    snapshot: Some(lower.clone()),
                    marks: vec![],
                    parents: vec![],
                },
            ];
            let mut c = ctx(TaskStatus::Delivering);
            c.stack = &stack;
            assert_eq!(
                failed_lower_pr(&current, &c, current.dequeued().unwrap()),
                None,
                "lower removal at {lower_removal_at} cannot explain follower removal at {follower_removal}"
            );
        }
    }

    #[test]
    fn stack_invalidated_does_not_attribute_a_failure_from_another_forge_host() {
        let mut lower = snapshot("bbbbbbbb2");
        lower.change.number = 6;
        lower.repo.host = "github.example".into();
        lower.merge_queue = Some(MergeQueueView {
            entry: None,
            removed: Some(QueueRemoval {
                reason: Some("FAILED_CHECKS".into()),
                ..removal("other-repo-failure")
            }),
        });
        let mut current = dequeued("follower-invalidated");
        current
            .merge_queue
            .as_mut()
            .unwrap()
            .removed
            .as_mut()
            .unwrap()
            .reason = Some("STACK_INVALIDATED".into());
        let stack = [
            crate::delivery::engine::decide::StackMember {
                repo: lower.repo.path.clone(),
                number: lower.change.number,
                snapshot: Some(lower.clone()),
                marks: vec![],
                parents: vec![],
            },
            crate::delivery::engine::decide::StackMember {
                repo: current.repo.path.clone(),
                number: current.change.number,
                snapshot: Some(current.clone()),
                marks: vec![],
                parents: vec![],
            },
        ];
        let mut c = ctx(TaskStatus::Delivering);
        c.stack = &stack;
        assert_eq!(
            failed_lower_pr(&current, &c, current.dequeued().unwrap()),
            None
        );

        current.stack = Some(crate::delivery::engine::model::StackView {
            membership: Some(crate::delivery::engine::model::StackMembership {
                number: 6,
                position: 2,
                size: 2,
                open: true,
                members: vec![6, current.change.number],
            }),
            read_at: NOW,
            since: None,
        });
        c.stack = &[];
        let stack_members = [lower];
        c.stack_members = &stack_members;
        assert_eq!(
            failed_lower_pr(&current, &c, current.dequeued().unwrap()),
            None
        );
    }

    #[test]
    fn failed_merge_group_job_is_in_activity_reason() {
        let mut s = dequeued("failed-job");
        s.merge_queue
            .as_mut()
            .unwrap()
            .removed
            .as_mut()
            .unwrap()
            .failed_jobs = vec!["test (1/4)".into(), "sqlite_scope_lint".into()];
        s.merge_queue
            .as_mut()
            .unwrap()
            .removed
            .as_mut()
            .unwrap()
            .failed_test = Some("test example::fails ... FAILED".into());
        s.merge_queue
            .as_mut()
            .unwrap()
            .removed
            .as_mut()
            .unwrap()
            .run_url = Some("https://github.com/acme/web/actions/runs/7".into());
        let a = act(rule(&s, &ctx(TaskStatus::Delivering), NOW));
        assert!(
            a.reason
                .contains("failed merge-group jobs: test (1/4), sqlite_scope_lint")
        );
        assert!(
            a.reason
                .contains("first failed test/panic: test example::fails ... FAILED")
        );
        assert!(
            a.reason
                .contains("merge-group run: https://github.com/acme/web/actions/runs/7")
        );
        let ActionKind::NoteDequeued {
            failed_jobs,
            failed_test,
            run_url,
            ..
        } = a.kind
        else {
            panic!("{:?}", a.kind);
        };
        assert_eq!(
            run_url.as_deref(),
            Some("https://github.com/acme/web/actions/runs/7")
        );
        assert_eq!(failed_jobs, ["test (1/4)", "sqlite_scope_lint"]);
        assert_eq!(
            failed_test.as_deref(),
            Some("test example::fails ... FAILED")
        );
    }
}
