//! Applying what the delivery engine read: PR state and merges, CI, reviews, the fallback
//! match by short id, and the source's health. Everything GitHub wrote (titles, check names,
//! review text) is third-party text: capped, defused and posted framed as information.

use time::OffsetDateTime;
use uuid::Uuid;

use super::landing::{Landing, landing};
use super::{DeliveryError, DeliveryService, signal_kind};
use crate::delivery::engine::forge::RecentChange;
use crate::delivery::links::{RepoRef, find_short_ids};
use crate::delivery::stages::implied_between;
use crate::domain::{
    Actor, Address, CiState, DeliverySignal, DeliveryStage, FindingState, HealthState, Importance,
    Message, MessageId, MessageKind, PrLinkedBy, PrState, ReviewState, SignalOutcome, SignalSource,
    Task, TaskEvent, TaskEventKind, TaskId, TaskPr, WakeTrigger, merge_commits, sha_listed,
    short_id,
};
use crate::events::Event;
use crate::mcp::defuse;
use crate::store::{
    CiWrite, LinkOutcome, LinkPrRequest, LiveReservation, NewTaskPr, Overlap, PrPathsWrite,
    PrSnapshot, ReservationSource, ReviewWrite, StageMove, cap_chars, overlaps_with, pr_file_globs,
};

/// At most this many failing check names are kept.
pub const MAX_FAILING: usize = 5;
/// Review items listed in one thread note; the rest are counted.
pub(super) const MAX_REVIEW_ITEMS: usize = 10;
/// Characters of one review or comment body quoted in a note.
const MAX_QUOTE: usize = 500;

/// What the engine read of a PR's reviews, for `DeliveryService::record_reviews`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewFacts {
    pub state: ReviewState,
    /// Commits Codex reviewed (lowercase; a receipt may name a prefix).
    pub codex_commits: Vec<String>,
    /// The commits of those whose round was clean (no findings in its summary).
    pub codex_clean_commits: Vec<String>,
    /// How many of `codex_commits` were re-checks (`engine::review::rechecks`): they do not
    /// count toward `review.max_rounds`.
    pub rechecks: usize,
    /// Whether a round requested now would count (the last round had valid blocking
    /// findings, or none is known).
    pub next_counted: bool,
    /// Review threads whose first comment carries a severity badge.
    pub findings: Vec<crate::store::NewFinding>,
    /// Findings settled now: answered (a reply by someone else) or outdated.
    pub settled: Vec<(i64, FindingState)>,
    /// The finding ids the forge still has, when every thread was read: a stored open
    /// finding missing from it was deleted and settles as outdated. `None`: not all read.
    pub present: Option<Vec<i64>>,
}

/// A PR that mentions a task's short id, offered on the task page when several do.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CandidatePr {
    pub number: i64,
    pub url: String,
    pub title: String,
}

/// Why a task with a PR is stuck in In PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stall {
    ClosedUnmerged,
    /// Merged into the branch of stack parent `parent`, whose chain was closed unmerged at
    /// PR `closed`: the work never reached the default branch.
    ParentClosed {
        parent: i64,
        closed: i64,
    },
    /// Merged into this branch, which is neither the repo's default nor a stack parent's.
    MergedInto(String),
}

/// Whether `pr` stalls its task: closed without merge, or merged while the task's stage is
/// still before Merged into a branch that does not lead to the default branch. A merge into
/// the default branch is Axle's own lag, not a stall, and a merge into a stack parent's
/// branch follows that parent (see `landing`). `known` holds the rows of `pr`'s stack
/// (`landing::lineage`).
pub fn stall(pr: &TaskPr, stage: Option<DeliveryStage>, known: &[TaskPr]) -> Option<Stall> {
    match pr.state {
        PrState::Closed => Some(Stall::ClosedUnmerged),
        PrState::Merged if stage.is_none_or(|s| s < DeliveryStage::Merged) => {
            match landing(pr, known) {
                Landing::NotMerged | Landing::Default { .. } | Landing::Follows { .. } => None,
                Landing::ParentClosed { parent, closed } => {
                    Some(Stall::ParentClosed { parent, closed })
                }
                Landing::Elsewhere(branch) => Some(Stall::MergedInto(branch)),
            }
        }
        _ => None,
    }
}

/// The PR that stalls a task, and why, across its whole stack (`stack`: its `task_prs` rows,
/// `known`: their `landing::lineage`): its current PR (`current_pr`) by `stall`, else another
/// merged PR of the stack that sits in a stack closed unmerged. That one keeps the task from
/// reaching Merged (`stack_merge`) whatever its current PR did. Another PR closed unmerged was
/// superseded, and another merge into an unrelated branch does not hold the task back, so
/// neither stalls it.
pub fn stack_stall<'a>(
    stack: &'a [TaskPr],
    stage: Option<DeliveryStage>,
    known: &[TaskPr],
) -> Option<(&'a TaskPr, Stall)> {
    let current = crate::store::current_pr(stack)?;
    if let Some(s) = stall(current, stage, known) {
        return Some((current, s));
    }
    stack
        .iter()
        .filter(|p| p.url != current.url && p.number.is_some())
        .find_map(|p| match stall(p, stage, known) {
            Some(s @ Stall::ParentClosed { .. }) => Some((p, s)),
            _ => None,
        })
}

/// The note for a task whose merged PR follows its stack parent: "Merged into #N's branch;
/// follows #N", naming the open PR the chain waits on when that is another one.
pub fn follows_note(pr: &TaskPr, stage: Option<DeliveryStage>, known: &[TaskPr]) -> Option<String> {
    if stage.is_some_and(|s| s >= DeliveryStage::Merged) {
        return None;
    }
    match landing(pr, known) {
        Landing::Follows { parent, waiting_on } if parent == waiting_on => {
            Some(format!("Merged into #{parent}'s branch; follows #{parent}"))
        }
        Landing::Follows { parent, waiting_on } => Some(format!(
            "Merged into #{parent}'s branch; follows #{parent} (waiting for #{waiting_on})"
        )),
        _ => None,
    }
}

/// One paragraph of third-party text, defused and cut short.
pub(super) fn quote(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut q = cap_chars(&flat, MAX_QUOTE);
    if flat.chars().count() > MAX_QUOTE {
        q.push('…');
    }
    defuse(&q)
}

impl DeliveryService {
    /// Tell the child owner that GitHub retargeted its stacked PR, or give the exact manual
    /// command when Axle could not write the change.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn notify_retarget(
        &self,
        task: &Task,
        number: i64,
        parent_number: i64,
        base: &str,
        command: bool,
        merge_guidance: &str,
        url: &str,
    ) -> Result<(), DeliveryError> {
        let base = defuse(&crate::delivery::engine::restack::shell_word(base));
        let body = if command {
            format!(
                "Parent PR merged. Retarget this child with `gh pr edit {number} --base {base}`. \
                 {merge_guidance}"
            )
        } else {
            format!("Parent PR merged; PR #{number} now targets `{base}`. {merge_guidance}")
        };
        // The PR the note is about, by its link (its number alone is not unique in a task).
        let body = format!("{body}\n\nPR: {url}");
        let subject =
            format!("Stacked PR #{number} retargeted after parent PR #{parent_number} merged");
        if self
            .store
            .task_thread(task.id)
            .await?
            .iter()
            .any(|message| message.subject.as_deref() == Some(subject.as_str()))
        {
            return Ok(());
        }
        let note = self.system_note(task, subject, body, false);
        let note = self.store.insert_message(&note, None).await?;
        self.notifier().message_created(&note).await;
        self.notifier()
            .changed(task, TaskEventKind::CiChanged)
            .await;
        Ok(())
    }

    /// Records the restack marker on the task of child PR `child_number` and one note
    /// telling its owner to restack `branches` onto the force-pushed parent: its own branch
    /// (last), after any ownerless branches stacked between it and the parent. The command
    /// touches only those branches, so a conflict in a branch above them cannot stop the push
    /// that tells the next owner. The engine advances the restack cursor only after the
    /// stable-ID wake is published. `base_tip`: the parent tip the child's history still
    /// contains, the rebase upstream unless an earlier note names one (`None`: no known tip
    /// is, so the note asks for a manual restack); the note reports the rewrite from
    /// `old_parent_tip`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn notify_restack(
        &self,
        task: &Task,
        child_number: i64,
        branches: &[(&str, &str)],
        parent_number: i64,
        parent_ref: &str,
        (old_parent_tip, base_tip): (&str, Option<&str>),
        new_parent_tip: &str,
    ) -> Result<(), DeliveryError> {
        use crate::delivery::engine::restack::shell_word;
        let old_tip = cap_chars(old_parent_tip, 64);
        let new_tip = cap_chars(new_parent_tip, 64);
        let (Some(((child_ref, _), between)), Some((_, first_head))) =
            (branches.split_last(), branches.first())
        else {
            return Ok(());
        };
        // The first branch is still based where it was when an earlier note named this
        // parent's previous rewrite (it has not moved since): restack it from that note's
        // upstream, not from the intermediate tip it never contained.
        let upstream = self
            .store
            .task_events(task.id)
            .await?
            .iter()
            .rev()
            .filter(|event| event.kind == TaskEventKind::Restack)
            .filter_map(|event| event.payload.as_ref())
            .find(|payload| {
                payload["child_number"] == child_number
                    && payload["parent_ref"] == parent_ref
                    && payload["new_parent_tip"] == old_parent_tip
                    && payload["first_head"] == *first_head
            })
            .and_then(|payload| payload["old_parent_tip"].as_str())
            .or(base_tip)
            .map(str::to_string);
        let known_upstream = upstream.is_some();
        let upstream = upstream.unwrap_or_else(|| old_parent_tip.to_string());
        // Each branch is rebased onto the (already rebased and pushed) one below it, from
        // that base's old head; the first onto the new parent from the parent's old tip. Each
        // is pushed before the next one starts, so a conflict higher up never holds back a
        // branch below it that others wait on. `git switch` creates a local branch from
        // `origin` when the clone has none yet, and the fast-forward brings a stale local
        // branch up to the fetched tip (it stops on a diverged one), so a push never drops
        // commits only `origin` had.
        // The old parent tip may be on no branch any more (a fresh clone lacks it): fetch it
        // by its id when it is missing.
        let upstream_word = shell_word(&cap_chars(&upstream, 64));
        let mut steps = vec![format!(
            "git fetch origin && {{ git cat-file -e {upstream_word} || git fetch origin \
             {upstream_word}; }}"
        )];
        let mut base = (format!("origin/{parent_ref}"), cap_chars(&upstream, 64));
        for (branch, head) in branches {
            steps.push(format!(
                "git switch {b} && git merge --ff-only {} && git rebase --onto {} {} && \
                 git push --force-with-lease origin {b}",
                shell_word(&format!("origin/{branch}")),
                shell_word(&base.0),
                shell_word(&base.1),
                b = shell_word(branch),
            ));
            base = (branch.to_string(), cap_chars(head, 64));
        }
        let command = defuse(&format!("`{}`", steps.join(" && ")));
        let instruction = if known_upstream {
            format!("run {command}.")
        } else {
            // A rebase from a tip the branch never contained would replay unrelated commits.
            format!(
                "its branch contains none of the parent's earlier heads, so there is no safe \
                 command: rebase it by hand onto `origin/{}`, keeping only your own commits, \
                 and push it with `--force-with-lease`.",
                defuse(&shell_word(parent_ref))
            )
        };
        let parent_label = defuse(&shell_word(parent_ref));
        let child_label = defuse(&shell_word(child_ref));
        let carried_note = if between.is_empty() {
            String::new()
        } else {
            let labels: Vec<String> = between
                .iter()
                .map(|(b, _)| format!("`{}`", defuse(&shell_word(b))))
                .collect();
            let how = if known_upstream {
                "so this command restacks and pushes them too"
            } else {
                "so restack and push them the same way first, bottom up"
            };
            format!(
                " The PRs on {} between yours and the parent have no owner, {how}.",
                labels.join(", ")
            )
        };
        let carried: Vec<&str> = between.iter().map(|(b, _)| *b).collect();
        self.restack_marker(
            task,
            child_number,
            &carried,
            parent_number,
            parent_ref,
            (&upstream, new_parent_tip),
            Some(first_head),
        )
        .await?;
        let subject = format!(
            "Restack PR #{child_number} after parent PR #{parent_number} was force-pushed to \
             {new_tip}"
        );
        let exists = self
            .store
            .task_thread(task.id)
            .await?
            .iter()
            .any(|message| message.subject.as_deref() == Some(subject.as_str()));
        if !exists {
            let note = self.system_note(
                task,
                subject,
                format!(
                    "Parent PR #{parent_number} (`{parent_label}`) was force-pushed from \
                     `{old_tip}` to `{new_tip}`. Restack your PR #{child_number} \
                     (`{child_label}`) onto it: {instruction}{carried_note} Never push \
                     `{parent_label}`, and leave the branches above yours alone (no \
                     `gh stack rebase --upstack` here): a PR stacked on yours gets its own \
                     note once your branch moves."
                ),
                true,
            );
            let note = self.store.insert_message(&note, None).await?;
            self.notifier().message_created(&note).await;
            self.notifier().changed(task, TaskEventKind::Restack).await;
        }
        Ok(())
    }

    /// The restack marker on `task` for child PR `child_number` after `parent_ref` (PR
    /// `parent_number`) moved to `new_parent_tip`, once. `carried`: the ownerless branches
    /// below it that its owner was told to restack and push too ([`Self::restack_carried`]).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn record_restack_marker(
        &self,
        task: &Task,
        child_number: i64,
        carried: &[&str],
        parent_number: i64,
        parent_ref: &str,
        old_parent_tip: &str,
        new_parent_tip: &str,
    ) -> Result<(), DeliveryError> {
        self.restack_marker(
            task,
            child_number,
            carried,
            parent_number,
            parent_ref,
            (old_parent_tip, new_parent_tip),
            None,
        )
        .await
    }

    /// The note after Axle restacked child PR `child_number` (`child_ref`) onto parent PR
    /// `parent_number`'s new head itself (`delivery.auto_restack`), with its restack marker;
    /// once per new parent tip.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn note_auto_restacked(
        &self,
        task: &Task,
        child_number: i64,
        child_ref: &str,
        parent_number: i64,
        parent_ref: &str,
        (old_parent_tip, new_parent_tip): (&str, &str),
        new_child_head: &str,
    ) -> Result<(), DeliveryError> {
        use crate::delivery::engine::restack::shell_word;
        self.record_restack_marker(
            task,
            child_number,
            &[],
            parent_number,
            parent_ref,
            old_parent_tip,
            new_parent_tip,
        )
        .await?;
        let short = |s: &str| cap_chars(s, 7);
        let subject = format!(
            "Restacked #{child_number} onto #{parent_number}'s new head {}",
            short(new_parent_tip)
        );
        let exists = self
            .store
            .task_thread(task.id)
            .await?
            .iter()
            .any(|message| message.subject.as_deref() == Some(subject.as_str()));
        if exists {
            return Ok(());
        }
        let branch = defuse(&shell_word(child_ref));
        let note = self.system_note(
            task,
            subject,
            format!(
                "Axle restacked #{child_number} onto #{parent_number}'s new head `{}`: parent PR \
                 #{parent_number} was force-pushed, your commits touched none of the paths it \
                 changed, and `{branch}` is now `{}`. Update your clone before you push again \
                 (`git switch {branch} && git pull --rebase`).",
                short(new_parent_tip),
                short(new_child_head),
            ),
            true,
        );
        let note = self.store.insert_message(&note, None).await?;
        self.notifier().message_created(&note).await;
        self.notifier().changed(task, TaskEventKind::Restack).await;
        Ok(())
    }

    /// [`Self::record_restack_marker`], plus `first_head`: the head of the first branch the
    /// note restacks, so a later rewrite of the same parent can tell it has not moved since.
    #[allow(clippy::too_many_arguments)]
    async fn restack_marker(
        &self,
        task: &Task,
        child_number: i64,
        carried: &[&str],
        parent_number: i64,
        parent_ref: &str,
        (old_parent_tip, new_parent_tip): (&str, &str),
        first_head: Option<&str>,
    ) -> Result<(), DeliveryError> {
        let exists = self.store.task_events(task.id).await?.iter().any(|event| {
            event.kind == TaskEventKind::Restack
                && event.payload.as_ref().is_some_and(|payload| {
                    payload["child_number"] == child_number
                        && payload["rewrite_parent_number"] == parent_number
                        && payload["rewrite_parent_tip"] == new_parent_tip
                })
        });
        if !exists {
            self.store
                .append_task_event(&crate::domain::TaskEvent {
                    id: Uuid::now_v7(),
                    task_id: task.id,
                    at: self.clock.now(),
                    actor: Actor::Human,
                    kind: TaskEventKind::Restack,
                    note: Some(format!("parent PR #{parent_number} was force-pushed")),
                    payload: Some(serde_json::json!({
                        "parent_number": parent_number,
                        "parent_ref": parent_ref,
                        "old_parent_tip": old_parent_tip,
                        "new_parent_tip": new_parent_tip,
                        "child_number": child_number,
                        "rewrite_parent_number": parent_number,
                        "rewrite_parent_tip": new_parent_tip,
                        "chain": [parent_number, child_number],
                        "carried": carried,
                        "first_head": first_head,
                    })),
                })
                .await?;
        }
        Ok(())
    }

    /// When the latest restack note for child PR `child_number` on `task` already told its
    /// owner to restack and push the ownerless branch `parent_ref` itself, the other carried
    /// branches whose push is still to be seen; `None` otherwise. That push is the owner's
    /// own step, not a new rewrite to be told about. Pushes may be observed in any order
    /// (a newer PR is often projected first), so only `parent_ref` is consumed.
    pub(crate) async fn restack_carried(
        &self,
        task: &Task,
        child_number: i64,
        parent_ref: &str,
    ) -> Result<Option<Vec<String>>, DeliveryError> {
        let events = self.store.task_events(task.id).await?;
        let Some(carried) = events
            .iter()
            .rev()
            .filter(|event| event.kind == TaskEventKind::Restack)
            .filter_map(|event| event.payload.as_ref())
            .find(|payload| payload["child_number"] == child_number)
            .and_then(|payload| payload["carried"].as_array())
        else {
            return Ok(None);
        };
        let carried: Vec<&str> = carried.iter().filter_map(|b| b.as_str()).collect();
        Ok(carried.contains(&parent_ref).then(|| {
            carried
                .iter()
                .filter(|b| **b != parent_ref)
                .map(|b| b.to_string())
                .collect()
        }))
    }

    pub(crate) async fn wake_restack_owner(
        &self,
        task: &Task,
        rewritten_tip: &str,
    ) -> Result<bool, DeliveryError> {
        let Some(wake) = &self.wake else {
            return Ok(true);
        };
        let Some(current) = self.store.get_task(task.id).await? else {
            return Ok(true);
        };
        match (current.owner_session_id, current.owner_agent_id) {
            (Some(_), _) => {
                let id = format!("restack-{}-{rewritten_tip}", current.id);
                wake.wake_restack_owner(&current, &id)
                    .await
                    .map_err(Into::into)
            }
            (None, Some(agent)) => {
                let id = format!("restack-{}-{rewritten_tip}", current.id);
                wake.wake_restack_agent(agent, &id)
                    .await
                    .map_err(Into::into)
            }
            (None, None) => Ok(true),
        }
    }

    pub(super) fn system_note(
        &self,
        task: &Task,
        subject: String,
        body: String,
        high: bool,
    ) -> Message {
        Message {
            id: MessageId::new(),
            project_id: Some(task.project_id),
            from: Actor::Human,
            to: Address::Task(task.id),
            subject: Some(subject),
            body,
            importance: if high {
                Importance::High
            } else {
                Importance::Normal
            },
            task_id: Some(task.id),
            reply_to: None,
            created_at: self.clock.now(),
            kind: MessageKind::System,
            options: Vec::new(),
        }
    }

    /// Records what the forge says of a PR, as the engine observed it: the row's snapshot
    /// columns, the end of a merged or closed PR's file reservations, its conflict episode,
    /// and a board refresh when anything shown changed. The stage moves, completions and
    /// notes are the engine's rules. Returns the task holding the PR, if any.
    ///
    /// A merged or closed PR first ends its task's ready-to-merge wait
    /// (`delivery::engine::waits::terminal`), before its row moves: once the row says merged
    /// or closed nothing projects the PR again, so a step that failed after would be lost.
    pub async fn apply_change(&self, s: &PrSnapshot) -> Result<Option<Task>, DeliveryError> {
        // Held through the row update, so no stack reading runs on a row this moves.
        let ready_step = if s.state != PrState::Open {
            let held = crate::delivery::engine::waits::lock().await;
            crate::delivery::engine::waits::terminal(&*self.store, s, self.clock.now()).await?;
            Some(held)
        } else {
            None
        };
        let open_prs = if s.state == PrState::Open {
            Vec::new()
        } else {
            self.live_pr_reservations(None).await?
        };
        let previous = self.store.update_pr_snapshot(s, self.clock.now()).await?;
        drop(ready_step);
        let Some(previous) = previous else {
            return Ok(None);
        };
        let Some(task) = self.store.get_task(previous.task_id).await? else {
            return Ok(None);
        };
        if previous.state == PrState::Open && s.state != PrState::Open {
            self.clear_pr_files(&task, previous.project_id, &s.repo, s.number, &open_prs)
                .await?;
        }
        self.track_conflict(&task, s, false).await?;
        let changed = previous.state != s.state
            || previous.head_sha.as_deref() != Some(s.head_sha.as_str())
            || previous.title.as_deref() != Some(cap_chars(&s.title, 200).as_str())
            || previous.base_ref.as_deref() != Some(s.base_ref.as_str())
            || (s.mergeable.is_some() && previous.mergeable != s.mergeable);
        if changed {
            self.notifier()
                .changed(&task, TaskEventKind::CiChanged)
                .await;
        }
        Ok(Some(task))
    }

    /// Records `pr`'s review facts as the engine read them (`ReviewFacts`): the review state,
    /// the rounds, the commits Codex reviewed, new findings and the findings settled now. No
    /// note: the engine's `findings_note` rule posts it. The review cursors are left as they
    /// are. Whether anything was written.
    pub async fn record_reviews(
        &self,
        task: &Task,
        pr: &TaskPr,
        facts: ReviewFacts,
    ) -> Result<bool, DeliveryError> {
        let Some(number) = pr.number else {
            return Ok(false);
        };
        let known = merge_commits(&pr.review_marks.codex_commits, &facts.codex_commits);
        let pending = pr.review_marks.requested_head.as_deref().is_some_and(|h| {
            pr.head_sha
                .as_deref()
                .is_some_and(|head| head.eq_ignore_ascii_case(h))
                && !sha_listed(&known, h)
        });
        let clean = crate::domain::merge_clean_commits(
            &pr.review_marks.codex_clean_commits,
            &facts.codex_commits,
            &facts.codex_clean_commits,
        );
        let new_commits = known.len() > pr.review_marks.codex_commits.len()
            || clean != pr.review_marks.codex_clean_commits;
        // Re-checks do not count; a pending request counts only when it asks for a counted
        // round. Commits known only from earlier reads count.
        let rounds = (known.len() - facts.rechecks.min(known.len())) as i64
            + i64::from(pending && facts.next_counted);
        let stored = self.store.review_findings(task.id).await?;
        let findings: Vec<_> = facts
            .findings
            .into_iter()
            .filter(|f| stored.iter().all(|k| k.comment_id != f.comment_id))
            .collect();
        let open = |id: i64| {
            stored
                .iter()
                .find(|f| f.comment_id == id)
                .is_none_or(|f| f.state == FindingState::Open)
        };
        let mut settled: Vec<(i64, FindingState)> = Vec::new();
        for (id, state) in facts.settled {
            if open(id) && settled.iter().all(|(s, _)| *s != id) {
                settled.push((id, state));
            }
        }
        // Stored open findings of this PR the forge no longer has (a complete thread list):
        // deleted, settled as outdated. A PR is its repository and number together: a task
        // may link PRs with the same number in two repositories.
        if let Some(present) = &facts.present {
            for f in stored.iter().filter(|f| {
                f.number == number
                    && f.repo.eq_ignore_ascii_case(&pr.repo)
                    && f.state == FindingState::Open
                    && !present.contains(&f.comment_id)
            }) {
                if settled.iter().all(|(s, _)| *s != f.comment_id) {
                    settled.push((f.comment_id, FindingState::Outdated));
                }
            }
        }
        if facts.state == pr.review_state
            && !new_commits
            && rounds == pr.review_rounds
            && findings.is_empty()
            && settled.is_empty()
            && pr.review_marks.next_counted == Some(facts.next_counted)
        {
            return Ok(false);
        }
        let applied = self
            .store
            .record_review(&ReviewWrite {
                task: task.id,
                number,
                review_state: facts.state,
                comment_cursor: pr.review_comment_cursor,
                review_cursor: pr.review_cursor,
                rounds: Some(rounds),
                next_counted: Some(facts.next_counted),
                // A full recount: it lowers the stored count too, when a counted round
                // became a re-check (its findings all rejected later).
                recount: Some(crate::store::RecountBase {
                    rounds: pr.review_rounds,
                    requested_head: pr.review_marks.requested_head.clone(),
                    codex_commits: pr.review_marks.codex_commits.clone(),
                }),
                repo: pr.repo.clone(),
                codex_commits: facts.codex_commits,
                codex_clean_commits: facts.codex_clean_commits,
                findings,
                settled,
                note: None,
                now: self.clock.now(),
            })
            .await?;
        if applied {
            self.notifier()
                .changed(task, TaskEventKind::CiChanged)
                .await;
        }
        Ok(applied)
    }

    /// The Merged move of `task` by its PR `m`, merged into the default branch, logged as
    /// signal `signal_id`.
    pub(super) async fn github_merge(
        &self,
        task: &Task,
        from: Option<DeliveryStage>,
        m: &TaskPr,
        signal_id: Uuid,
    ) -> Result<Option<Task>, DeliveryError> {
        let now = self.clock.now();
        let to = DeliveryStage::Merged;
        let Some(moved) = self
            .store
            .advance_stage(&StageMove {
                task: task.id,
                to,
                implied: implied_between(from, to),
                signal_id: Some(signal_id),
                detail: Some(serde_json::json!({ "sha": m.merge_commit_sha })),
                actor: Actor::Human,
                token: None,
                now,
                unblock: Some(self.unblock_rule()),
            })
            .await?
        else {
            return Ok(None);
        };
        self.store
            .insert_signal(&merge_signal(task, m, signal_id, now))
            .await?;
        self.publish_unblocked(&moved.unblocked).await;
        let kind = if moved.delivered {
            TaskEventKind::Delivered
        } else {
            TaskEventKind::StageReached
        };
        self.notifier()
            .announce(
                &moved.task,
                kind,
                Some("merged on GitHub"),
                Actor::Human,
                None,
                &moved.children_complete,
                &moved.ancestors,
            )
            .await;
        Ok(Some(moved.task))
    }

    /// Records the CI word of `pr` at `head_sha` without a note: the engine's `ci_note` rule
    /// posts it.
    pub async fn record_ci(
        &self,
        task: &Task,
        pr: &TaskPr,
        head_sha: &str,
        state: CiState,
        failing: Vec<String>,
    ) -> Result<(), DeliveryError> {
        let written = self
            .store
            .set_ci(&CiWrite {
                task: task.id,
                repo: pr.repo.clone(),
                number: pr.number.unwrap_or_default(),
                head_sha: head_sha.to_string(),
                state,
                failing,
                note: None,
                now: self.clock.now(),
            })
            .await?;
        if written.is_some_and(|w| w.changed) {
            self.notifier()
                .changed(task, TaskEventKind::CiChanged)
                .await;
        }
        Ok(())
    }

    /// Records `pr`'s merge-queue entry at `head_sha` as the engine read it at `observed_at`
    /// (`None`: not queued), and refreshes the boards when it changed.
    pub async fn record_queue(
        &self,
        task: &Task,
        pr: &TaskPr,
        head_sha: &str,
        queue: Option<crate::domain::PrQueue>,
        observed_at: time::OffsetDateTime,
    ) -> Result<(), DeliveryError> {
        let Some(number) = pr.number else {
            return Ok(());
        };
        let written = self
            .store
            .set_pr_queue(&crate::store::PrQueueWrite {
                task: task.id,
                repo: pr.repo.clone(),
                number,
                head_sha: head_sha.to_string(),
                queue,
                observed_at,
            })
            .await?;
        if written == Some(true) {
            self.notifier()
                .changed(task, TaskEventKind::CiChanged)
                .await;
        }
        Ok(())
    }

    /// Records the files `pr` changes at `head_sha` (names as GitHub lists them, `truncated`
    /// when the list was cut at `MAX_PR_FILES`, `listed` when it is the forge's own file list
    /// rather than a stand-in, see `PrPathsWrite::listed`) as the task's `pr` reservations.
    /// When they change (a new head or a new set), each other task whose open PR in the same
    /// repository's project (the PR's, not always the task's) starts
    /// or stops changing the same files gets a `pr_overlap` event on this task (no message:
    /// Needs you shows an overlap only once it lasts, see `ui::needs`), and the boards of
    /// every overlapping task refresh. Returns whether the store took the write (the PR still
    /// at that head).
    pub async fn apply_pr_files(
        &self,
        task: &Task,
        pr: &TaskPr,
        head_sha: &str,
        files: &[String],
        truncated: bool,
        listed: bool,
    ) -> Result<bool, DeliveryError> {
        let Some(number) = pr.number else {
            return Ok(false);
        };
        let (paths, skipped) = pr_file_globs(files);
        let now = self.clock.now();
        // The PR's files are its repository's: compared with the reservations in that
        // repository's project, which is not the task's for a PR linked from another one.
        let project = pr.project_id;
        let live = self.store.live_reservations(Some(project), now).await?;
        let overlaps = overlaps_with(task.id, project, &paths, &live);
        let prs: Vec<LiveReservation> = live
            .iter()
            .filter(|r| r.source == ReservationSource::Pr)
            .cloned()
            .collect();
        // Per PR on both sides: this PR's own files, and each other task's PR by its number.
        let old_paths = own_pr_paths(task.id, project, number, &prs);
        let before = pr_overlaps(task, project, &old_paths, &prs);
        let after = pr_overlaps(task, project, &paths, &prs);
        let Some(recorded) = self
            .store
            .record_pr_paths(&PrPathsWrite {
                task: task.id,
                repo: pr.repo.clone(),
                number,
                head_sha: Some(head_sha.to_string()),
                paths,
                truncated,
                skipped,
                listed,
                notes: Vec::new(),
                now,
            })
            .await?
        else {
            return Ok(false);
        };
        if recorded.changed {
            self.record_overlaps(task, number, &before, &after).await?;
            self.notifier()
                .changed(&recorded.task, TaskEventKind::PrPaths)
                .await;
            for o in &overlaps {
                self.notifier()
                    .changed(&o.task, TaskEventKind::PrPaths)
                    .await;
            }
        }
        Ok(true)
    }

    /// The live `pr` reservations, in `project` or every project.
    async fn live_pr_reservations(
        &self,
        project: Option<crate::domain::ProjectId>,
    ) -> Result<Vec<LiveReservation>, DeliveryError> {
        Ok(self
            .store
            .live_reservations(project, self.clock.now())
            .await?
            .into_iter()
            .filter(|r| r.source == ReservationSource::Pr)
            .collect())
    }

    /// Ends the `pr` reservations of `task`'s PR `repo`#`number` (merged or closed; its
    /// repository is `project`'s), and the overlaps they had; its other PRs keep theirs.
    /// `prs` are the live `pr` reservations read before the PR's new state was stored, which
    /// ended its own.
    async fn clear_pr_files(
        &self,
        task: &Task,
        project: crate::domain::ProjectId,
        repo: &str,
        number: i64,
        prs: &[LiveReservation],
    ) -> Result<(), DeliveryError> {
        let old_paths = own_pr_paths(task.id, project, number, prs);
        let before = pr_overlaps(task, project, &old_paths, prs);
        let cleared = self
            .store
            .record_pr_paths(&PrPathsWrite {
                task: task.id,
                repo: repo.to_string(),
                number,
                head_sha: None,
                paths: Vec::new(),
                truncated: false,
                skipped: 0,
                listed: false,
                notes: Vec::new(),
                now: self.clock.now(),
            })
            .await?;
        if let Some(c) = cleared
            && c.changed
        {
            self.record_overlaps(task, number, &before, &[]).await?;
            self.notifier()
                .changed(&c.task, TaskEventKind::PrPaths)
                .await;
        }
        Ok(())
    }

    /// Appends a `pr_overlap` event to `task` for each other task whose open PR started
    /// (in `after`, not `before`) or stopped (in `before`, not `after`) changing the same
    /// files as `task`'s PR `number`. Payload: `overlapping`, `other_task`, `number`,
    /// `other_number` and, on a start, up to `MAX_REVIEW_ITEMS` of the shared `files`.
    async fn record_overlaps(
        &self,
        task: &Task,
        number: i64,
        before: &[Overlap],
        after: &[Overlap],
    ) -> Result<(), DeliveryError> {
        // One pair per other task's PR: a task with a stack of PRs overlaps once per PR.
        let has = |list: &[Overlap], x: &Overlap| {
            list.iter().any(|o| o.task.id == x.task.id && o.pr == x.pr)
        };
        let started = after.iter().filter(|o| !has(before, o)).map(|o| (o, true));
        let stopped = before.iter().filter(|o| !has(after, o)).map(|o| (o, false));
        let now = self.clock.now();
        for (o, overlapping) in started.chain(stopped).collect::<Vec<_>>() {
            let theirs =
                o.pr.map_or_else(|| "its open PR".to_string(), |n| format!("PR #{n}"));
            let note = if overlapping {
                format!(
                    "PR #{number} and {theirs} (task {}) change the same files",
                    short_id(o.task.id)
                )
            } else {
                format!(
                    "PR #{number} and {theirs} (task {}) no longer change the same files",
                    short_id(o.task.id)
                )
            };
            let mut payload = serde_json::json!({
                "overlapping": overlapping,
                "other_task": o.task.id.to_string(),
                "number": number,
                "other_number": o.pr,
            });
            if overlapping {
                payload["files"] =
                    serde_json::json!(o.mine.iter().take(MAX_REVIEW_ITEMS).collect::<Vec<_>>());
            }
            self.store
                .append_task_event(&TaskEvent {
                    id: Uuid::now_v7(),
                    task_id: task.id,
                    at: now,
                    actor: Actor::Human,
                    kind: TaskEventKind::PrOverlap,
                    note: Some(note),
                    payload: Some(payload),
                })
                .await?;
        }
        Ok(())
    }

    /// After review feedback or a failing-CI note was posted into `task`'s thread: wakes the
    /// owner's session (`trigger`: `ReviewActivity` or `CiFailing`, as a human post does), or, when no session holds the task, one idle
    /// session of the owner's agent to read its inbox. The note is Axle's own, outside the
    /// peer-wake budget; the woken agent finds the reviewers' text framed as information.
    /// Runs after the commit: a failure is logged, never returned.
    pub(super) async fn wake_for_github(&self, task: &Task, trigger: WakeTrigger) {
        let Some(wake) = &self.wake else {
            return;
        };
        let current = match self.store.get_task(task.id).await {
            Ok(Some(t)) => t,
            Ok(None) => return,
            Err(e) => {
                eprintln!(
                    "axl: failed to wake for GitHub activity on task {}: {e}",
                    task.id
                );
                return;
            }
        };
        let woken = match (current.owner_session_id, current.owner_agent_id) {
            (Some(_), _) => wake.wake_owner(&current, trigger, None).await.map(|_| ()),
            (None, Some(agent)) => wake.wake_agent(agent, trigger).await.map(|_| ()),
            (None, None) => Ok(()),
        };
        if let Err(e) = woken {
            eprintln!(
                "axl: failed to wake for GitHub activity on task {}: {e}",
                task.id
            );
        }
    }

    /// The fallback match over `pulls` (a repo's recently updated PRs). A task with no PR is
    /// linked to the one PR whose head branch or title holds its short id; tasks with several
    /// matches are returned with them (nothing is linked). A task that already holds PRs gets
    /// every open PR whose head branch holds its short id added to its stack (a stacked PR its
    /// agent did not report); a title match never adds to it. A PR linked to any task is never
    /// moved or replaced. A linked PR's state is written by its next observation.
    pub async fn link_fallback(
        &self,
        repo: &RepoRef,
        pulls: &[RecentChange],
    ) -> Result<Vec<(TaskId, Vec<CandidatePr>)>, DeliveryError> {
        let mut several = Vec::new();
        let tasks = self.store.fallback_candidates(&repo.to_string()).await?;
        let ids: Vec<TaskId> = tasks.iter().map(|t| t.id).collect();
        let held = if ids.is_empty() {
            Vec::new()
        } else {
            self.store.task_prs(&ids).await?
        };
        for task in tasks {
            let sid = short_id(task.id);
            let has_pr = held.iter().any(|p| p.task_id == task.id);
            if has_pr {
                for pull in pulls.iter().filter(|p| {
                    p.open
                        && find_short_ids(&p.source_branch).contains(&sid)
                        && !held
                            .iter()
                            .any(|h| h.repo == repo.to_string() && h.number == Some(p.number))
                }) {
                    self.fallback_link(repo, &task, pull.number, PrLinkedBy::BranchMatch)
                        .await?;
                }
                continue;
            }
            let matches: Vec<(&RecentChange, PrLinkedBy)> = pulls
                .iter()
                .filter_map(|p| {
                    if find_short_ids(&p.source_branch).contains(&sid) {
                        Some((p, PrLinkedBy::BranchMatch))
                    } else if find_short_ids(&p.title).contains(&sid) {
                        Some((p, PrLinkedBy::TitleMatch))
                    } else {
                        None
                    }
                })
                .collect();
            match matches.as_slice() {
                [] => {}
                [(pull, how)] => {
                    self.fallback_link(repo, &task, pull.number, *how).await?;
                }
                many => several.push((
                    task.id,
                    many.iter()
                        .map(|(p, _)| CandidatePr {
                            number: p.number,
                            url: format!("https://github.com/{repo}/pull/{}", p.number),
                            title: cap_chars(&p.title, 200),
                        })
                        .collect(),
                )),
            }
        }
        Ok(several)
    }

    /// Links PR `number` to `task` by the fallback match (`how`), if it is linked nowhere yet.
    async fn fallback_link(
        &self,
        repo: &RepoRef,
        task: &Task,
        number: i64,
        how: PrLinkedBy,
    ) -> Result<(), DeliveryError> {
        let outcome = self
            .store
            .link_pr(&LinkPrRequest {
                task: task.id,
                pr: NewTaskPr {
                    repo: repo.to_string(),
                    number: Some(number),
                    url: format!("https://github.com/{repo}/pull/{number}"),
                    linked_by: how,
                    project_id: None,
                },
                actor: Actor::Human,
                token: None,
                now: self.clock.now(),
            })
            .await?;
        if let LinkOutcome::Linked { task: t, .. } = outcome {
            self.notifier().changed(&t, TaskEventKind::PrLinked).await;
        }
        Ok(())
    }

    /// Sets a GitHub source scope's health; a change is published for the banner.
    pub async fn set_health(
        &self,
        scope: &str,
        state: HealthState,
        until: Option<OffsetDateTime>,
    ) -> Result<bool, DeliveryError> {
        let changed = self
            .store
            .set_github_health(scope, state, until, self.clock.now())
            .await?;
        if changed && let Some(bus) = &self.events {
            bus.emit(Event::DeliveryHealthChanged {
                scope: scope.to_string(),
                state: state.as_str().to_string(),
            })
            .await;
        }
        Ok(changed)
    }
}

/// The paths `task`'s PR `number` in `project`'s repository reserves in `prs` (live `pr`
/// reservations, one per PR).
fn own_pr_paths(
    task: TaskId,
    project: crate::domain::ProjectId,
    number: i64,
    prs: &[LiveReservation],
) -> Vec<String> {
    prs.iter()
        .filter(|r| r.task.id == task && r.project_id == project && r.pr == Some(number))
        .flat_map(|r| r.paths.iter().cloned())
        .collect()
}

/// The other tasks' open PRs in `project` whose files overlap `paths`: one entry per PR,
/// named by its own number (`overlaps_with` alone gives one per task).
fn pr_overlaps(
    task: &Task,
    project: crate::domain::ProjectId,
    paths: &[String],
    prs: &[LiveReservation],
) -> Vec<Overlap> {
    prs.iter()
        .flat_map(|r| overlaps_with(task.id, project, paths, std::slice::from_ref(r)))
        .collect()
}

/// The GitHub signal logged with `task`'s Merged move by its PR `m`.
pub(super) fn merge_signal(
    task: &Task,
    m: &TaskPr,
    id: Uuid,
    now: time::OffsetDateTime,
) -> DeliverySignal {
    DeliverySignal {
        id,
        project_id: task.project_id,
        kind: signal_kind(DeliveryStage::Merged),
        source: SignalSource::Github,
        version: None,
        sha: m.merge_commit_sha.clone(),
        environment: None,
        url: Some(cap_chars(&m.url, 2048)).filter(|u| u.starts_with("https://")),
        delivery_id: None,
        outcome: SignalOutcome::Applied,
        matched: 1,
        received_at: now,
    }
}
