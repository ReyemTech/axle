//! The rule pass: after each drain, every in-flight PR (and, for `SETTLED_FOLLOW`, every PR
//! of a task that just left the in-flight set) with a stored snapshot goes through `decide`.
//! A live pass (`with_live`) performs the actions of the rules the engine owns (every
//! built-in rule, and an embedder's rule set to `engine`); the rest are recorded in shadow,
//! and shadow rules are compared with the legacy poller when one exists.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::json;
use uuid::Uuid;

use super::ancestry::Ancestry;
use super::backfill::{BackfillPr, backfill};
use super::compare::{
    AUTO_COMPLETE_REOPEN, CAP_COMMENT, EngineSide, NO_LEGACY, NoteSeen, OldEvidence, OldSide,
    SETTLED_FOLLOW, SHADOW_WINDOW, engine_reopen_side, engine_side, old_completed_at,
    old_reopen_side, old_side, split_lifecycle, verdict,
};
use super::decide::auto_complete::{parent_rank, stack_landing};
use super::decide::auto_merge::{self, AutoMergeContext, Candidate, Mode};
use super::decide::marks::{
    CAP_REACHED, PATCH_HASH, REQUESTED_HEAD, REVIEWED_COMMITS, REVIEWED_HEAD,
};
use super::decide::stack_order::{
    self, Coordinator, OrderAsk, SetMember, SiblingSet, StackOrderContext, ThreadPost,
};
use super::decide::{
    Decision, DeliveryContext, Extensions, MAX_PARENTS, MAX_STACK_PARENTS, REVIEW_REQUEST_TIMEOUT,
    RuleContext, RuleId, StackMember, TaskLink, decide, no_extensions,
};
use super::execute::{Executor, LivePr, PrDecisions};
use super::forge::ObserveError;
use super::log::LogSink;
use super::model::{CrState, FieldSet, ForgeKind, ForgeRepo, PrSnapshot};
use super::owners::{Owner, builtin, owner};
use super::perform::Performer;
use super::registry::{ActionHandlers, RuleRegistry};
use super::review::ReviewService;
use crate::clock::Clock;
use crate::delivery::github::credentials::{GithubCredentials, TokenPurpose};
use crate::delivery::links::RepoRef;
use crate::domain::{MessageKind, TaskEventKind, TaskPr};
use crate::store::{
    BranchSide, DecisionKind, ENGINE_LIST_MAX, EngineAction, EngineActionFilter, EngineMark,
    InFlight, PrKey, ReadPath, SendState, ShadowDiffFilter, ShadowDiffWrite, ShadowVerdict, Store,
    StoreResult,
};

/// The most stacked PRs above a bottom PR that `auto_merge` reads.
pub const MAX_STACK_ABOVE: usize = 10;

/// The PRs `auto_merge`'s upward walk visits from a bottom PR, nearest first, and why it
/// stopped before running out of PRs (`None`: the stack simply ends).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackWalk {
    pub prs: Vec<i64>,
    pub end: Option<String>,
}

/// The upward walk from PR `start` (head branch `branch`) over the open in-flight rows of
/// `repo`: one PR per level, whose base is the branch below. Two PRs on one branch (a
/// fork), a cycle, or `MAX_STACK_ABOVE` PRs end it. The bottom PR loads its prefix from
/// this walk, and a PR above it is covered by the bottom's decision only when it is on it.
pub fn stack_walk(all: &[InFlight], repo: &str, branch: &str, start: i64) -> StackWalk {
    let mut prs = Vec::new();
    let mut head = branch.to_string();
    let mut seen: HashSet<i64> = HashSet::from([start]);
    loop {
        let mut kids: Vec<(i64, Option<&str>)> = all
            .iter()
            .filter(|g| {
                g.pr.repo.eq_ignore_ascii_case(repo)
                    && g.pr.state == crate::domain::PrState::Open
                    && g.pr.base_ref.as_deref() == Some(head.as_str())
            })
            .filter_map(|g| g.pr.number.map(|n| (n, g.pr.head_ref.as_deref())))
            .collect();
        kids.sort_by_key(|(n, _)| *n);
        kids.dedup_by_key(|(n, _)| *n);
        let end = match kids.as_slice() {
            [] => None,
            [(n, _)] if !seen.insert(*n) => Some(format!("a cycle at #{n}")),
            [(n, Some(next))] => {
                if prs.len() == MAX_STACK_ABOVE {
                    Some(format!(
                        "it reads at most {MAX_STACK_ABOVE} PRs above the bottom"
                    ))
                } else {
                    prs.push(*n);
                    head = (*next).to_string();
                    continue;
                }
            }
            [(n, None)] => {
                prs.push(*n);
                None
            }
            many => Some(format!(
                "sibling PRs {} both target `{head}`",
                many.iter()
                    .map(|(n, _)| format!("#{n}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        };
        return StackWalk { prs, end };
    }
}

/// Why the bottom's walk does not reach the PR at the end of `wanted` (the PRs from just
/// above `bottom` up to it), or `None` when it does.
pub fn walk_misses(walk: &StackWalk, wanted: &[i64], bottom: i64) -> Option<String> {
    for (i, n) in wanted.iter().enumerate() {
        match walk.prs.get(i) {
            Some(m) if m == n => continue,
            Some(m) => {
                return Some(format!(
                    "the stack walk from #{bottom} goes to #{m}, not #{n}"
                ));
            }
            None => {
                let at = walk.prs.last().copied().unwrap_or(bottom);
                let why = walk.end.as_deref().unwrap_or("no linked PR continues it");
                return Some(format!(
                    "the stack walk from #{bottom} ends at #{at}: {why}"
                ));
            }
        }
    }
    None
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PassReport {
    /// PRs decided on.
    pub prs: usize,
    pub decisions: usize,
    /// Shadow diffs written.
    pub diffs: usize,
    /// Marks and sends the backfill wrote.
    pub backfilled: usize,
    /// Open PRs not decided on because their snapshot was older than the pass allows
    /// (`RulePass::with_max_snapshot_age`).
    pub stale: usize,
}

/// The lifecycle policy's AND on auto-complete: an `auto_complete` completion the built-in
/// criteria decided is turned into a skip when `allow` refuses it. Nothing else changes, so a
/// policy can only narrow auto-complete, never widen it.
pub(crate) fn narrow_auto_complete(
    decisions: Vec<super::decide::Decision>,
    allow: impl Fn() -> bool,
) -> Vec<super::decide::Decision> {
    use super::decide::{ActionKind, Decision};
    decisions
        .into_iter()
        .map(|d| match &d {
            Decision::Act(a)
                if a.rule == RuleId::AUTO_COMPLETE
                    && matches!(
                        a.kind,
                        ActionKind::CompleteClean { .. } | ActionKind::CompleteMerged { .. }
                    )
                    && !allow() =>
            {
                Decision::skip(
                    RuleId::AUTO_COMPLETE,
                    "the lifecycle policy holds this completion back".to_string(),
                )
            }
            _ => d,
        })
        .collect()
}

pub struct RulePass {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    host: String,
    /// The provider writes would use; `None` means no write credential anywhere. Shadow mode
    /// resolves it as live mode would, so `review_round` decides on the same write-credential
    /// availability as the old poller (which requests rounds with the merge token). Nothing is
    /// sent: each action is recorded as pending, "not sent (shadow)", with the key of the
    /// credential it would use.
    write: Option<Arc<dyn GithubCredentials>>,
    reviewer: Arc<dyn ReviewService>,
    executor: Executor,
    handlers: Arc<ActionHandlers>,
    /// Whether rules the engine owns are performed (`with_live`); otherwise every rule is
    /// recorded in shadow.
    live: bool,
    registry: Arc<RuleRegistry>,
    extensions: Arc<Extensions>,
    /// An open PR whose snapshot is older than this is not decided on (`None`: any age).
    max_snapshot_age: Option<time::Duration>,
    /// Ancestry reads for `stack_order` (`with_ancestry`); `None`: only the stored commits
    /// prove a rebase.
    ancestry: Option<Arc<dyn Ancestry>>,
    /// The lifecycle policy: may hold an auto-complete back (`with_lifecycle`).
    lifecycle: Arc<crate::service::lifecycle::Lifecycle>,
    log: LogSink,
    /// Reads a PR no task links again before it is taken as an open stack parent or
    /// sibling (`with_forge`); `None`: such a PR is taken only when the newest repository
    /// read refreshed it.
    forge: Option<Arc<dyn super::forge::Forge>>,
    /// This pass's answers of `confirm_open`, by PR, so each PR costs one read a pass.
    rereads: std::sync::Mutex<HashMap<PrKey, Result<PrSnapshot, String>>>,
}

/// What `RulePass::parents` found: the parents nearest first, the numbers of those no task
/// links, and why open PRs no task links on the branch the child targets were not taken.
#[derive(Default)]
struct Parents {
    prs: Vec<PrSnapshot>,
    unlinked: Vec<i64>,
    unread: Vec<String>,
}

/// The old poller's review marks on `pr` as in-memory engine marks: the commits Codex
/// reviewed, the reviewed head's patch hash (the facts DE 7 backfills) and whether the review
/// cap was reached, and the head it last asked the reviewer to review (`requested_head`,
/// without a time: the old poller does not keep one). The snapshot reads only the latest
/// conversation comments, so a request comment can be past it; the recorded head keeps that
/// request pending until the reviewer has a round on it.
pub fn virtual_marks(key: &PrKey, pr: &TaskPr, now: time::OffsetDateTime) -> Vec<EngineMark> {
    let marks = &pr.review_marks;
    let mut out = Vec::new();
    let head = pr.head_sha.clone().unwrap_or_default();
    if !marks.codex_commits.is_empty() {
        out.push(EngineMark {
            key: key.clone(),
            head_sha: head.clone(),
            rule: "review_round".into(),
            detail: json!({ REVIEWED_COMMITS: marks.codex_commits }),
            created_at: now,
        });
    }
    if let (Some(h), Some(hash)) = (&marks.diff_head, &marks.diff_hash) {
        out.push(EngineMark {
            key: key.clone(),
            head_sha: h.clone(),
            rule: "review_round".into(),
            detail: json!({ REVIEWED_HEAD: h, PATCH_HASH: hash }),
            created_at: now,
        });
    }
    if let Some(h) = marks.requested_head.as_ref().filter(|h| !h.is_empty()) {
        out.push(EngineMark {
            key: key.clone(),
            head_sha: h.clone(),
            rule: "review_round".into(),
            detail: json!({ REQUESTED_HEAD: h }),
            created_at: now,
        });
    }
    if marks.cap_reached {
        out.push(EngineMark {
            key: key.clone(),
            head_sha: head,
            rule: "review_round".into(),
            detail: json!({ CAP_REACHED: true }),
            created_at: now,
        });
    }
    out
}

/// The merge commit the old poller's merged completion names: the stack's landing on the
/// default branch (legacy `complete_on_merge` recorded the commit `stack_merge` landed with,
/// which the task's Merged stage holds), not a follower's own merge into its parent's
/// branch. The Merged stage's recorded commit, else `landing`, else the PR's own.
pub fn landing_evidence(
    stages: &[crate::domain::TaskStageRow],
    landing: Option<String>,
    own: Option<&str>,
) -> Option<String> {
    stages
        .iter()
        .find(|r| r.stage == crate::domain::DeliveryStage::Merged)
        .and_then(|r| r.detail.as_ref())
        .and_then(|d| d["sha"].as_str().map(str::to_string))
        .or(landing)
        .or(own.map(str::to_string))
}

/// How old the oldest of the `needs` fields of `snap` is at `now` when that is more than
/// `max` and the PR is open; `None` otherwise (and for no fields). A field counts from
/// `taken_at`, or from a later patch that moved it (`fresh_at`). A merged or closed PR is
/// not read again, so its snapshot ages by design.
pub fn stale_by(
    snap: &PrSnapshot,
    needs: FieldSet,
    max: time::Duration,
    now: time::OffsetDateTime,
) -> Option<time::Duration> {
    // A full read stamps its fields with its start; they count from `taken_at`, as before.
    let at = needs
        .iter()
        .map(|f| snap.fresh_at(f).max(snap.taken_at))
        .min()?;
    let age = now - at;
    (snap.change.state == CrState::Open && age > max).then_some(age)
}

/// Records what `review_round` needs to carry a review across a rebase or restack, before
/// the PR is decided: `snap`'s head's patch context (`PATCH_MARK`, a new one whenever its
/// target branch or patch hash changes, `patch_mark_due`) and, when the reviewer's newest
/// round carries forward to the head (`carry_from`), the carry (`CARRY_MARK`, a
/// reviewed-head mark that auto-complete and the stack read). A mark is added to `marks`
/// as stored: this call's, or the row a concurrent pass wrote first under the same key. A failed
/// write is logged and left out, so the PR is decided as if nothing carried (a round is
/// spent, as before). Only an open PR's head is recorded.
pub async fn record_review_carry(
    store: &dyn Store,
    key: &PrKey,
    snap: &PrSnapshot,
    reviewer: &dyn ReviewService,
    marks: &mut Vec<EngineMark>,
    now: time::OffsetDateTime,
    log: &LogSink,
) {
    use super::decide::marks::CARRIED_AT;
    use super::decide::review_round::{
        CARRIED_FROM, CARRIED_HASH, CARRIED_TARGET, CARRY_MARK, carry_from, carry_holds,
        patch_contexts, patch_mark_due,
    };
    if snap.change.state != CrState::Open {
        return;
    }
    let head = snap.change.head_sha.as_str();
    let put = |rule: String, detail: serde_json::Value, what: &'static str| async move {
        let wrote = store
            .put_engine_mark(&crate::store::EngineMarkWrite {
                key,
                head_sha: head,
                rule: &rule,
                detail: &detail,
                now,
            })
            .await;
        match wrote {
            Ok(true) => Some(EngineMark {
                key: key.clone(),
                head_sha: head.to_string(),
                rule,
                detail,
                created_at: now,
            }),
            // A concurrent pass wrote this head's mark first: decide with its row.
            Ok(false) => match store.engine_marks(key).await {
                Ok(stored) => stored
                    .into_iter()
                    .find(|m| m.rule == rule && m.head_sha.eq_ignore_ascii_case(head)),
                Err(e) => {
                    log(format!(
                        "engine: rule pass {}#{}: {what} mark: {e}",
                        key.repo_path, key.number
                    ));
                    None
                }
            },
            Err(e) => {
                log(format!(
                    "engine: rule pass {}#{}: {what} mark: {e}",
                    key.repo_path, key.number
                ));
                None
            }
        }
    };
    if let Some((rule, detail)) = patch_mark_due(snap, marks)
        && let Some(m) = put(rule, detail, "patch").await
    {
        marks.push(m);
    }
    // A review already carried to this head (this engine's `CARRY_MARK`, or the old
    // poller's reviewed-head mark).
    // A carry from another patch context (a retarget since) no longer holds.
    let carried = marks.iter().filter(|m| carry_holds(m, snap)).any(|m| {
        m.detail
            .get(REVIEWED_HEAD)
            .and_then(|v| v.as_str())
            .is_some_and(|h| h.eq_ignore_ascii_case(head))
    });
    if carried {
        return;
    }
    let Some(c) = carry_from(snap, &reviewer.rounds(snap), marks) else {
        return;
    };
    let at = now
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    // Bound to the head's current patch context (its `seq` names the mark, so a later
    // context that carries again gets its own).
    let target = snap.change.target_branch.as_str();
    let Some(ctx) = patch_contexts(marks, head).pop().filter(|p| {
        p.target.as_deref() == Some(target) && p.hash.as_deref() == Some(c.hash.as_str())
    }) else {
        return;
    };
    let detail = json!({
        REVIEWED_HEAD: head,
        CARRIED_FROM: c.from,
        CARRIED_AT: at,
        CARRIED_TARGET: target,
        CARRIED_HASH: c.hash,
    });
    if let Some(m) = put(format!("{CARRY_MARK}#{}", ctx.seq), detail, "carry").await {
        marks.push(m);
    }
}

/// The review-cap comment on `s`'s PR, as the comparator's `CAP_COMMENT` evidence entry.
fn cap_comment(s: &PrSnapshot, reviewer: &dyn ReviewService) -> Option<NoteSeen> {
    s.conversation
        .comments
        .iter()
        .filter(|c| reviewer.is_cap_note(&c.body))
        .map(|c| c.created_at)
        .min()
        .map(|at| NoteSeen {
            subject: CAP_COMMENT.to_string(),
            body: String::new(),
            at,
        })
}

impl RulePass {
    pub fn new(
        store: Arc<dyn Store>,
        clock: Arc<dyn Clock>,
        host: String,
        write: Option<Arc<dyn GithubCredentials>>,
        reviewer: Arc<dyn ReviewService>,
        log: LogSink,
    ) -> Self {
        Self {
            executor: Executor::shadow(store.clone()),
            handlers: Arc::new(ActionHandlers::new()),
            live: false,
            registry: Arc::new(RuleRegistry::builtin()),
            extensions: Arc::new(no_extensions().clone()),
            max_snapshot_age: None,
            ancestry: None,
            lifecycle: Arc::default(),
            forge: None,
            rereads: std::sync::Mutex::default(),
            store,
            clock,
            host,
            write,
            reviewer,
            log,
        }
    }

    /// Reads a stacked PR's open parent (or sibling) that no task links again with `forge`
    /// when the newest repository read did not refresh it: only linked PRs are read one by
    /// one once they leave the open list, and a repository with more open PRs than one pass
    /// reads may never have a read that lists them all.
    pub fn with_forge(mut self, forge: Arc<dyn super::forge::Forge>) -> Self {
        self.forge = Some(forge);
        self
    }

    /// Runs the rules in `registry` instead of the built-in ones.
    pub fn with_rules(mut self, registry: Arc<RuleRegistry>) -> Self {
        self.registry = registry;
        self
    }

    /// Records custom action kinds with `handlers`.
    pub fn with_handlers(mut self, handlers: Arc<ActionHandlers>) -> Self {
        self.executor = Executor::shadow(self.store.clone()).with_handlers(handlers.clone());
        self.handlers = handlers;
        self
    }

    /// Performs the actions of the rules the engine owns (`owners::owner`) with `performer`;
    /// call after `with_handlers`.
    pub fn with_live(mut self, performer: Arc<dyn Performer>) -> Self {
        self.executor = Executor::shadow(self.store.clone())
            .with_handlers(self.handlers.clone())
            .live(performer);
        self.live = true;
        self
    }

    /// Does not decide on an open PR whose snapshot is older than `max`: the drain did not
    /// refresh it (a failed read, a stopped observe), so its reviews, CI and threads may be
    /// out of date. The engine passes twice its reconcile interval.
    pub fn with_max_snapshot_age(mut self, max: time::Duration) -> Self {
        self.max_snapshot_age = Some(max);
        self
    }

    /// Asks `ancestry` whether an upper PR's head contains the chosen lower PR's head when the
    /// upper's stored commit list was cut (`stack_order`). Each answer is cached as a mark on
    /// the upper PR's head, so one pair of heads costs one read.
    pub fn with_ancestry(mut self, ancestry: Arc<dyn Ancestry>) -> Self {
        self.ancestry = Some(ancestry);
        self
    }

    /// Asks `lifecycle`'s policy before an auto-complete completes a task (it can only hold
    /// one back); the built-in policy by default.
    pub fn with_lifecycle(mut self, lifecycle: Arc<crate::service::lifecycle::Lifecycle>) -> Self {
        self.lifecycle = lifecycle;
        self
    }

    /// Hands `extensions` to every rule (`RuleContext::extensions`).
    pub fn with_extensions(mut self, extensions: Arc<Extensions>) -> Self {
        self.extensions = extensions;
        self
    }

    /// The write credential's key (`CredentialSource::key`) for `repo`, or `None` (no provider,
    /// none for the repo, or it cannot be used).
    async fn write_key(&self, repo: &RepoRef) -> Option<String> {
        let write = self.write.as_ref()?;
        match write.source_for(repo, TokenPurpose::Merge).await {
            Ok(source) => source.map(|s| s.key()),
            Err(e) => {
                (self.log)(format!("engine: write credential for {repo}: {e}"));
                None
            }
        }
    }

    /// The stored snapshot of `number` in `key`'s repository.
    async fn snapshot_of(&self, key: &PrKey, number: i64) -> StoreResult<Option<PrSnapshot>> {
        let k = PrKey {
            number,
            ..key.clone()
        };
        Ok(self
            .store
            .pr_snapshot(&k)
            .await?
            .and_then(|s| PrSnapshot::from_stored(&s).ok()))
    }

    /// The task's PRs in stack order with their stored snapshots and their own marks (the
    /// stored engine marks plus the old poller's as `virtual_marks`), so a sibling's review
    /// carried across a rebase-only push counts as the old poller counts it. Each member is
    /// read under its own repository (a task can span repositories, and two of its PRs can
    /// share a number), and a merged member carries its stack parents, so a task-level rule
    /// can tell whether its work reached the default branch. A done task delivering a late
    /// link (`store::late_link`) is decided by its late links alone: its PRs from before it
    /// was done are no longer followed, so their stored state would hold it back forever.
    async fn stack(
        &self,
        f: &InFlight,
        key: &PrKey,
        now: time::OffsetDateTime,
        completed_at: Option<time::OffsetDateTime>,
        source: super::local_review::Source,
    ) -> StoreResult<Vec<StackMember>> {
        let mut out = Vec::new();
        let prs = self.store.task_prs(&[f.task.id]).await?;
        let late_cutoff = if f.task.status == crate::domain::TaskStatus::Delivering {
            completed_at
        } else {
            f.task.done_at
        };
        let late = prs.iter().any(|p| crate::store::late_link(&f.task, p))
            || (f.task.status == crate::domain::TaskStatus::Delivering
                && late_cutoff.is_some_and(|done| {
                    prs.iter().any(|p| p.number.is_some() && p.linked_at > done)
                }));
        for pr in prs {
            if late && late_cutoff.is_some_and(|done| pr.linked_at <= done) {
                continue;
            }
            let Some(number) = pr.number else { continue };
            let Some(repo) = RepoRef::parse(&pr.repo) else {
                continue;
            };
            let k = PrKey {
                repo_path: repo.to_string(),
                number,
                ..key.clone()
            };
            let mut marks = self.store.engine_marks(&k).await?;
            marks.extend(virtual_marks(&k, &pr, now));
            marks
                .extend(super::local_review::stored_receipt_marks(&*self.store, &k, source).await?);
            let snapshot = self.snapshot_of(&k, number).await?;
            let parents = match &snapshot {
                Some(s) if s.change.state == CrState::Merged => {
                    self.parents(&repo, s, pr.stacked_on.map(|(_, p)| p), MAX_PARENTS)
                        .await?
                        .prs
                }
                _ => Vec::new(),
            };
            out.push(StackMember {
                repo: k.repo_path.clone(),
                number,
                snapshot,
                marks,
                parents,
            });
        }
        Ok(out)
    }

    /// Stored snapshots of the PRs whose source branch `snap` targets, then theirs, nearest
    /// first: linked PRs of any task, at most `limit`. A branch no linked PR has as its head
    /// falls back to the open PR whose head it is, linked to no task
    /// (`Store::open_snapshots_by_branch`), confirmed open (`confirm_open`).
    /// `recorded`: the parent number the child's row records (`stacked_on`), which ranks
    /// first (`parent_rank`); each parent's own row gives the next level's.
    async fn parents(
        &self,
        repo: &RepoRef,
        snap: &PrSnapshot,
        recorded: Option<i64>,
        limit: usize,
    ) -> StoreResult<Parents> {
        let key = snap.key();
        let mut out: Vec<PrSnapshot> = Vec::new();
        let mut unlinked: Vec<i64> = Vec::new();
        let mut unread: Vec<String> = Vec::new();
        let mut last_read: Option<Option<time::OffsetDateTime>> = None;
        let mut branch = snap.change.target_branch.clone();
        let mut want = recorded;
        while out.len() < limit {
            let rows = self
                .store
                .prs_by_branch(&repo.to_string(), &branch, BranchSide::Head)
                .await?;
            // A PR a row links, unread yet, is not taken for an unlinked one below.
            let linked: Vec<i64> = rows.iter().filter_map(|r| r.number).collect();
            let mut found: Option<(PrSnapshot, Option<i64>)> = None;
            for pr in rows {
                let Some(n) = pr.number else { continue };
                if n == snap.change.number || out.iter().any(|p| p.change.number == n) {
                    continue;
                }
                if let Some(s) = self.snapshot_of(&key, n).await?
                    && s.change.source_branch == branch
                {
                    let better = found
                        .as_ref()
                        .is_none_or(|(f, _)| parent_rank(&s, want) > parent_rank(f, want));
                    if better {
                        found = Some((s, pr.stacked_on.map(|(_, p)| p)));
                    }
                }
            }
            // No linked parent, or only a merged or closed one the child's row does not
            // record (a reused branch): an open PR no task links on that head is the parent.
            let fallback = found.as_ref().is_none_or(|(f, _)| {
                f.change.state != CrState::Open && want != Some(f.change.number)
            });
            if fallback {
                // Highest number first, past any the checks turn down (a reused branch).
                for stored in self
                    .store
                    .open_snapshots_by_branch(
                        &key.forge,
                        &key.host,
                        &key.repo_path,
                        &branch,
                        BranchSide::Head,
                    )
                    .await?
                {
                    let Ok(s) = PrSnapshot::from_stored(&stored) else {
                        continue;
                    };
                    let n = s.change.number;
                    if s.change.source_branch != branch
                        || n == snap.change.number
                        || linked.contains(&n)
                        || out.iter().any(|p| p.change.number == n)
                    {
                        continue;
                    }
                    if last_read.is_none() {
                        last_read = Some(self.last_repo_read(&key).await?);
                    }
                    match self.confirm_open(s, last_read.flatten(), true).await? {
                        Ok(fresh) if fresh.change.source_branch == branch => {
                            unlinked.push(n);
                            found = Some((fresh, None));
                            break;
                        }
                        Ok(fresh) => {
                            if out.is_empty() {
                                unread.push(format!(
                                    "#{n} (not linked to a task) is no longer on `{branch}` \
                                     (now `{}`)",
                                    fresh.change.source_branch
                                ));
                            }
                        }
                        Err(why) => {
                            if out.is_empty() {
                                unread.push(format!(
                                    "#{n} on `{branch}` (not linked to a task) not taken: {why}"
                                ));
                            }
                        }
                    }
                }
            }
            let Some((parent, next)) = found else { break };
            branch = parent.change.target_branch.clone();
            want = next;
            out.push(parent);
        }
        Ok(Parents {
            prs: out,
            unlinked,
            unread,
        })
    }

    /// When the newest repository-level read of `key`'s repository started (any outcome),
    /// if one is logged.
    async fn last_repo_read(&self, key: &PrKey) -> StoreResult<Option<time::OffsetDateTime>> {
        Ok(self
            .store
            .latest_engine_observations()
            .await?
            .into_iter()
            .find(|o| {
                o.key.forge == key.forge
                    && o.key.host.eq_ignore_ascii_case(&key.host)
                    && o.key.repo_path.eq_ignore_ascii_case(&key.repo_path)
            })
            .map(|o| o.started_at))
    }

    /// `s` (a stored open snapshot of a PR no task links) as it is now: as stored when the
    /// newest repository read (started at `last_read`) refreshed it, else read again with the
    /// forge, once a pass. `Err` says why it is not taken: no longer open, its head not in
    /// this repository when `same_repo` (a parent: a fork's branch only shares the name), or
    /// the read failed (a capped budget, a limit, no forge). A re-read that finds the PR
    /// merged or closed is stored; one that finds it open is not, so the next pass reads it
    /// again instead of taking it for a repository read's.
    async fn confirm_open(
        &self,
        s: PrSnapshot,
        last_read: Option<time::OffsetDateTime>,
        same_repo: bool,
    ) -> StoreResult<Result<PrSnapshot, String>> {
        let here = |p: &PrSnapshot| !same_repo || p.change.cross_repository == Some(false);
        if !here(&s) {
            return Ok(Err(
                "its head is not known to be in this repository".to_string()
            ));
        }
        if last_read.is_some_and(|start| s.taken_at >= start) {
            return Ok(Ok(s));
        }
        let key = s.key();
        let cached = self.rereads.lock().unwrap().get(&key).cloned();
        let answer = match cached {
            Some(done) => done,
            None => {
                let answer = match &self.forge {
                    None => Err("not re-read (no forge read here)".to_string()),
                    Some(forge) => match super::source::run(
                        crate::store::WorkOrigin::Rule,
                        Some("re-read of an unlinked PR".into()),
                        forge.observe_one(&s.repo, s.change.number, None),
                    )
                    .await
                    {
                        (Ok(Some(mut fresh)), source) => {
                            // A single read has no stack view, and the stored one may be out
                            // of date: membership stays unknown until a repository pass reads
                            // the stacks.
                            fresh.stack = None;
                            if fresh.change.state == CrState::Open {
                                Ok(fresh)
                            } else {
                                self.store_reread(&fresh, &source).await;
                                Err(format!("re-read, it is {}", fresh.change.state.as_str()))
                            }
                        }
                        (Ok(None), _) => Err("re-read, the forge shows no such PR".to_string()),
                        (Err(e @ ObserveError::BudgetCapped { .. }), _) => {
                            Err(format!("not re-read: {e}"))
                        }
                        (Err(e), _) => Err(format!("not re-read: {}", e.class())),
                    },
                };
                self.rereads.lock().unwrap().insert(key, answer.clone());
                answer
            }
        };
        Ok(match answer {
            Ok(fresh) if !here(&fresh) => {
                Err("re-read, its head is not in this repository".to_string())
            }
            other => other,
        })
    }

    /// Stores a merged or closed PR read again by `confirm_open` as the observer would (its
    /// merge recorded first), so later passes no longer list it as open. A failure is
    /// logged: the answer still holds.
    async fn store_reread(&self, s: &PrSnapshot, source: &crate::store::Source) {
        // The observer's write: rebased onto the stored row, so a webhook patch received
        // while this read ran is kept.
        let stored =
            super::patch::store_read(&*self.store, s, Some(source), self.clock.now()).await;
        let problem = match stored {
            Ok(super::patch::ReadStored::Contended) => {
                Some("the snapshot kept changing while it was written".to_string())
            }
            Ok(_) => None,
            Err(e) => Some(e.to_string()),
        };
        if let Some(e) = problem {
            (self.log)(format!(
                "engine: rule pass: storing re-read PR #{}: {e}",
                s.change.number
            ));
        }
    }

    /// Stored snapshots of the other open PRs (linked to any task) whose target branch is
    /// `snap`'s or one of `parents'`, when that is not the default branch: siblings on a
    /// branch of the chain `stack_register` would register. On the head branch of a parent
    /// no task links (`unlinked`), open PRs no task links count too
    /// (`Store::open_snapshots_by_branch`); the second list holds their numbers.
    async fn siblings(
        &self,
        repo: &RepoRef,
        snap: &PrSnapshot,
        parents: &[PrSnapshot],
        unlinked: &[i64],
    ) -> StoreResult<(Vec<PrSnapshot>, Vec<i64>)> {
        let key = snap.key();
        let chain: Vec<i64> = std::iter::once(snap.change.number)
            .chain(parents.iter().map(|p| p.change.number))
            .collect();
        let mut branches: Vec<&str> = Vec::new();
        for b in std::iter::once(snap)
            .chain(parents)
            .map(|p| p.change.target_branch.as_str())
        {
            if snap.change.default_branch.as_deref() != Some(b) && !branches.contains(&b) {
                branches.push(b);
            }
        }
        let mut out: Vec<PrSnapshot> = Vec::new();
        let mut unlinked_out: Vec<i64> = Vec::new();
        let mut last_read: Option<Option<time::OffsetDateTime>> = None;
        for branch in branches {
            for pr in self
                .store
                .prs_by_branch(&repo.to_string(), branch, BranchSide::Base)
                .await?
            {
                let Some(n) = pr.number else { continue };
                if chain.contains(&n) || out.iter().any(|p| p.change.number == n) {
                    continue;
                }
                if let Some(s) = self.snapshot_of(&key, n).await?
                    && s.change.state == CrState::Open
                    && s.change.target_branch == branch
                {
                    out.push(s);
                }
            }
            // The other children of a parent no task links need not be linked either.
            let under_unlinked = parents
                .iter()
                .any(|p| p.change.source_branch == branch && unlinked.contains(&p.change.number));
            if !under_unlinked {
                continue;
            }
            for stored in self
                .store
                .open_snapshots_by_branch(
                    &key.forge,
                    &key.host,
                    &key.repo_path,
                    branch,
                    BranchSide::Base,
                )
                .await?
            {
                let Ok(s) = PrSnapshot::from_stored(&stored) else {
                    continue;
                };
                let n = s.change.number;
                if chain.contains(&n)
                    || out.iter().any(|p| p.change.number == n)
                    || s.change.target_branch != branch
                {
                    continue;
                }
                if last_read.is_none() {
                    last_read = Some(self.last_repo_read(&key).await?);
                }
                // One that cannot be read again still counts: an unknown sibling holds the
                // stack back rather than letting a linear stack hide it.
                let kept = match self
                    .confirm_open(s.clone(), last_read.flatten(), false)
                    .await?
                {
                    Ok(fresh) if fresh.change.target_branch == branch => Some(fresh),
                    Ok(_) => None,
                    Err(why) if why.starts_with("not re-read") => Some(s),
                    Err(_) => None,
                };
                if let Some(k) = kept {
                    unlinked_out.push(k.change.number);
                    out.push(k);
                }
            }
        }
        Ok((out, unlinked_out))
    }

    /// Stored snapshots of the other members of the forge stack `snap` is in, by its stack
    /// view (any task: a stack can hold PRs of several tasks), for `stack_register`.
    async fn stack_members(&self, snap: &PrSnapshot) -> StoreResult<Vec<PrSnapshot>> {
        let Some(m) = snap.stack.as_ref().and_then(|v| v.membership.as_ref()) else {
            return Ok(Vec::new());
        };
        let key = snap.key();
        let mut out = Vec::new();
        for n in m
            .members
            .iter()
            .copied()
            .filter(|n| *n != snap.change.number)
        {
            if let Some(s) = self.snapshot_of(&key, n).await? {
                out.push(s);
            }
        }
        Ok(out)
    }

    /// The task linked to PR `number` (head branch `source`) in `repo`, if any.
    async fn linked_task(
        &self,
        repo: &RepoRef,
        number: i64,
        source: &str,
    ) -> StoreResult<Option<crate::domain::Task>> {
        let rows = self
            .store
            .prs_by_branch(&repo.to_string(), source, BranchSide::Head)
            .await?;
        let mut found = None;
        for pr in rows.iter().filter(|p| p.number == Some(number)) {
            if let Some(t) = self.store.get_task(pr.task_id).await? {
                let live = !matches!(
                    t.status,
                    crate::domain::TaskStatus::Done | crate::domain::TaskStatus::Cancelled
                );
                if live {
                    return Ok(Some(t));
                }
                found.get_or_insert(t);
            }
        }
        Ok(found)
    }

    /// Open ordering rounds this PR can close after its live chain stops reaching them.
    async fn orphaned_order_tasks_for_pr(
        &self,
        key: &PrKey,
        number: i64,
    ) -> StoreResult<Vec<stack_order::Orphan>> {
        let mut out = Vec::new();
        for mark in self.store.engine_marks(key).await? {
            if mark.head_sha != stack_order::MARK_HEAD && mark.head_sha != stack_order::MEMBER_HEAD
            {
                continue;
            }
            let Some((_, parent, prs)) = stack_order::parse_mark_rule(&mark.rule) else {
                continue;
            };
            let ours = if mark.head_sha == stack_order::MARK_HEAD {
                parent == number
            } else {
                prs.contains(&number)
            };
            if !ours {
                continue;
            }
            if let Some(orphan) = self.order_orphan(key, parent, prs).await?
                && !out
                    .iter()
                    .any(|existing: &stack_order::Orphan| existing.task == orphan.task)
            {
                out.push(orphan);
            }
        }
        Ok(out)
    }

    /// What `stack_order` reads for `snap`: the sibling set on its own target branch (it and
    /// `siblings` targeting it, below an open parent), and every set an ordering mark on its
    /// parent or grandparent records with it in it (a lower PR left alone on the parent's
    /// branch, or an upper PR already moved onto the lower one). Each set carries its
    /// members' snapshots and tasks, the coordinator, and the ordering task with its thread.
    /// Empty while `delivery.register_stacks` is off.
    async fn stack_order(
        &self,
        repo: &RepoRef,
        snap: &PrSnapshot,
        parents: &[PrSnapshot],
        siblings: &[PrSnapshot],
        unlinked_siblings: &[i64],
        settings: &crate::settings::Effective,
    ) -> StoreResult<StackOrderContext> {
        let mut out = StackOrderContext {
            sets: Vec::new(),
            orphans: Vec::new(),
            escalate_after: time::Duration::hours(settings.escalate_after_hours()),
        };
        let key = snap.key();
        let number = snap.change.number;
        // Rounds the live chain no longer reaches, found through this PR's own marks.
        // Read on every pass, the PR's open or not: once the parent merges or closes,
        // GitHub retargets the siblings, and nothing else leads back to the round.
        if settings.register_stacks() || snap.change.state != CrState::Open {
            out.orphans = self.orphaned_order_tasks_for_pr(&key, number).await?;
        }
        if !settings.register_stacks() {
            return Ok(out);
        }
        if snap.change.state != CrState::Open {
            return Ok(out);
        }
        // (parent snapshot, sorted numbers)
        let mut wanted: Vec<(PrSnapshot, Vec<i64>)> = Vec::new();
        for parent in parents.iter().take(2) {
            let pkey = parent.key();
            for m in self.store.engine_marks(&pkey).await? {
                if m.head_sha != stack_order::MARK_HEAD {
                    continue;
                }
                let Some((_, p, prs)) = stack_order::parse_mark_rule(&m.rule) else {
                    continue;
                };
                if p == parent.change.number && prs.contains(&number) {
                    wanted.push((parent.clone(), prs));
                }
            }
        }
        if let Some(parent) = parents
            .first()
            .filter(|p| p.change.state == CrState::Open)
            .filter(|p| p.change.source_branch == snap.change.target_branch)
        {
            let mut prs: Vec<i64> = siblings
                .iter()
                .filter(|x| x.change.target_branch == snap.change.target_branch)
                .map(|x| x.change.number)
                .collect();
            // No round with a PR no task links: no pass runs for it, so it could never be
            // told to move and the round would never close. `stack_register` leaves that set
            // to the owner.
            let unlinked_member = prs.iter().any(|n| unlinked_siblings.contains(n));
            if !prs.is_empty() && !unlinked_member {
                prs.push(number);
                prs.sort_unstable();
                prs.dedup();
                // A round still open on this parent for a different set that shares a PR
                // (a sibling joined or left mid-round): finish it first, so two ordering
                // tasks never pick competing bottoms. The set is asked again once it closes.
                let mut busy = false;
                for m in self.store.engine_marks(&parent.key()).await? {
                    if m.head_sha != stack_order::MARK_HEAD
                        || m.detail[stack_order::MARK_CLOSED].as_bool() == Some(true)
                    {
                        continue;
                    }
                    if let Some((_, p, w)) = stack_order::parse_mark_rule(&m.rule)
                        && p == parent.change.number
                        && w != prs
                        && w.iter().any(|n| prs.contains(n))
                    {
                        // Only while its task is still live: one closed by hand ends the round.
                        let live = match m.detail[stack_order::MARK_TASK]
                            .as_str()
                            .and_then(|t| Uuid::parse_str(t).ok())
                        {
                            Some(t) => self
                                .store
                                .get_task(crate::domain::TaskId::from(t))
                                .await?
                                .is_some_and(|t| {
                                    !matches!(
                                        t.status,
                                        crate::domain::TaskStatus::Done
                                            | crate::domain::TaskStatus::Cancelled
                                    )
                                }),
                            None => false,
                        };
                        if live {
                            busy = true;
                            break;
                        }
                    }
                }
                if !busy
                    && !wanted
                        .iter()
                        .any(|(p, w)| p.change.number == parent.change.number && *w == prs)
                {
                    wanted.push((parent.clone(), prs));
                }
            }
        }
        for (parent, prs) in wanted {
            let parent_task = self
                .linked_task(repo, parent.change.number, &parent.change.source_branch)
                .await?;
            let mut members = Vec::new();
            let mut tasks = Vec::new();
            for n in &prs {
                let snapshot = if *n == number {
                    Some(snap.clone())
                } else {
                    self.snapshot_of(&key, *n).await?
                };
                let task = match &snapshot {
                    Some(s) => self.linked_task(repo, *n, &s.change.source_branch).await?,
                    None => None,
                };
                // Another PR's snapshot is read as stored: one the drain did not refresh
                // holds an old head, which proves no rebase. A closed PR is not read again,
                // but it may reopen: an old closed snapshot cancels no round either.
                let now = self.clock.now();
                let stale = *n != number
                    && snapshot.as_ref().is_some_and(|s| {
                        self.max_snapshot_age.is_some_and(|max| {
                            stale_by(s, FieldSet::ALL, max, now).is_some()
                                || (s.change.state == CrState::Closed && now - s.taken_at > max)
                        })
                    });
                // The set waits for that read: ask for it.
                if stale && let Some(s) = &snapshot {
                    super::queue::enqueue_read(&*self.store, &s.key(), now).await?;
                }
                members.push(SetMember {
                    number: *n,
                    snapshot,
                    stale,
                    task: task.as_ref().map(|t| t.id.as_uuid()),
                    owner: task
                        .as_ref()
                        .and_then(|t| t.owner_agent_id)
                        .map(|a| a.as_uuid()),
                });
                tasks.push(task);
            }
            // The coordinator: the live agent holding the parent PR's task; else the owner of
            // the parent task every sibling's task shares; else the human.
            let held = |t: &crate::domain::Task| {
                (t.owner_session_id.is_some()
                    && !matches!(
                        t.status,
                        crate::domain::TaskStatus::Done | crate::domain::TaskStatus::Cancelled
                    ))
                .then_some(t.owner_agent_id)
                .flatten()
            };
            let mut coordinator = parent_task.as_ref().and_then(held);
            if coordinator.is_none() {
                let shared: Option<crate::domain::TaskId> = match tasks.first() {
                    Some(Some(first)) => first.parent_id.filter(|p| {
                        tasks
                            .iter()
                            .all(|t| t.as_ref().is_some_and(|t| t.parent_id == Some(*p)))
                    }),
                    _ => None,
                };
                if let Some(p) = shared
                    && let Some(t) = self.store.get_task(p).await?
                {
                    coordinator = held(&t).or(t.owner_agent_id);
                }
            }
            let coordinator =
                coordinator.map_or(Coordinator::Human, |a| Coordinator::Agent(a.as_uuid()));
            let rule = stack_order::mark_rule(&key.repo_path, parent.change.number, &prs);
            let mark = self
                .store
                .engine_marks(&parent.key())
                .await?
                .into_iter()
                .find(|m| m.rule == rule && m.head_sha == stack_order::MARK_HEAD);
            // A mark whose task the engine closed: the set formed again, a new round.
            let mut previous = None;
            let mark = match mark {
                Some(m) if m.detail[stack_order::MARK_CLOSED].as_bool() == Some(true) => {
                    previous = m.detail[stack_order::MARK_TASK]
                        .as_str()
                        .and_then(|t| Uuid::parse_str(t).ok());
                    None
                }
                other => other,
            };
            let ask = match mark {
                None => None,
                Some(m) => {
                    let task = m.detail[stack_order::MARK_TASK]
                        .as_str()
                        .and_then(|t| Uuid::parse_str(t).ok());
                    match task {
                        None => None,
                        Some(task) => {
                            let id = crate::domain::TaskId::from(task);
                            let row = self.store.get_task(id).await?;
                            let status = row.as_ref().map(|t| t.status);
                            let thread = self.order_thread(row.as_ref(), id).await?;
                            Some(OrderAsk {
                                task,
                                status,
                                asked_at: m.detail[stack_order::MARK_ASKED_AT]
                                    .as_str()
                                    .and_then(|a| {
                                        time::OffsetDateTime::parse(
                                            a,
                                            &time::format_description::well_known::Rfc3339,
                                        )
                                        .ok()
                                    })
                                    .unwrap_or(m.created_at),
                                coordinator: m.detail[stack_order::MARK_COORDINATOR]
                                    .as_str()
                                    .and_then(|a| Uuid::parse_str(a).ok()),
                                escalated: !m.detail[stack_order::MARK_ESCALATED_AT].is_null(),
                                closing: m.detail[stack_order::MARK_CLOSING].as_bool()
                                    == Some(true),
                                thread,
                            })
                        }
                    }
                }
            };
            let ancestry = self.ancestry_pairs(&members).await?;
            let rebased = self
                .rebased(&key, snap, &members, ask.as_ref(), &ancestry)
                .await?;
            out.sets.push(SiblingSet {
                parent,
                parent_task: parent_task.map(|t| t.id.as_uuid()),
                members,
                ancestry,
                coordinator,
                ask,
                previous,
                rebased,
            });
        }
        Ok(out)
    }

    /// The ordering task's thread, oldest first. The task's opening message is the facts body
    /// the engine wrote (its recommendation names a PR "at the bottom"): never an answer.
    async fn order_thread(
        &self,
        row: Option<&crate::domain::Task>,
        id: crate::domain::TaskId,
    ) -> StoreResult<Vec<ThreadPost>> {
        let title = row.map(|t| t.title.clone());
        Ok(self
            .store
            .task_thread(id)
            .await?
            .into_iter()
            .enumerate()
            .map(|(i, m)| ThreadPost {
                engine: m.kind == MessageKind::System
                    || (i == 0 && title.is_some() && m.subject == title),
                body: m.body,
                at: m.created_at,
            })
            .collect())
    }

    /// The open round of sibling set `prs` on parent PR `parent` (in `key`'s repository), when
    /// the live chain no longer reaches it: the parent PR merged or closed, every sibling
    /// did, or fewer than two siblings are still in it (open on the parent's branch, or on
    /// another such sibling's) and no live sibling's pass reaches it. `None` while the set
    /// stands, without a mark, once the engine closed it, or once its task is finished.
    async fn order_orphan(
        &self,
        key: &PrKey,
        parent: i64,
        prs: Vec<i64>,
    ) -> StoreResult<Option<stack_order::Orphan>> {
        let pkey = PrKey {
            number: parent,
            ..key.clone()
        };
        let rule = stack_order::mark_rule(&key.repo_path, parent, &prs);
        let Some(m) = self
            .store
            .engine_marks(&pkey)
            .await?
            .into_iter()
            .find(|m| m.rule == rule && m.head_sha == stack_order::MARK_HEAD)
        else {
            return Ok(None);
        };
        if m.detail[stack_order::MARK_CLOSED].as_bool() == Some(true) {
            return Ok(None);
        }
        let Some(task) = m.detail[stack_order::MARK_TASK]
            .as_str()
            .and_then(|t| Uuid::parse_str(t).ok())
        else {
            return Ok(None);
        };
        let id = crate::domain::TaskId::from(task);
        let row = self.store.get_task(id).await?;
        match row.as_ref().map(|t| t.status) {
            None => return Ok(None),
            // Closed by the engine, its `closed` flag lost: the close runs again to write it.
            Some(st @ (crate::domain::TaskStatus::Done | crate::domain::TaskStatus::Cancelled)) => {
                if m.detail[stack_order::MARK_CLOSING].as_bool() != Some(true) {
                    return Ok(None);
                }
                return Ok(Some(stack_order::Orphan {
                    task,
                    parent,
                    prs,
                    done: st == crate::domain::TaskStatus::Done,
                    why: format!("the ordering task {task} is {}", st.as_str()),
                }));
            }
            Some(_) => {}
        }
        let mut members = Vec::new();
        for n in &prs {
            members.push((*n, self.snapshot_of(key, *n).await?));
        }
        let why = match self.snapshot_of(key, parent).await? {
            Some(p) if p.change.state != CrState::Open => {
                format!("parent PR #{parent} is {}", p.change.state.as_str())
            }
            _ if members
                .iter()
                .all(|(_, s)| s.as_ref().is_some_and(|s| s.change.state != CrState::Open)) =>
            {
                format!(
                    "siblings {} all merged or closed",
                    prs.iter()
                        .map(|n| format!("#{n}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
            // The parent is open: the round still stands while two or more siblings are in
            // it, open and on the parent's branch, or on the branch of another sibling that
            // is (an order being carried out, as `decide_set` reads "inside" the set). One
            // closed and another retargeted elsewhere by hand leaves a broken round, and the
            // open parent does not keep it alive. While a live (open, non-draft) sibling is
            // still in it, that sibling's pass reaches the round through its chain and
            // `decide_set` closes it; only a round no such pass reaches is closed here. A
            // sibling not read yet counts as a live one in it.
            Some(p) => {
                let base = &p.change.source_branch;
                let on_base: Vec<&str> = members
                    .iter()
                    .filter_map(|(_, s)| s.as_ref())
                    .filter(|s| s.change.state == CrState::Open && s.change.target_branch == *base)
                    .map(|s| s.change.source_branch.as_str())
                    .collect();
                let inside = |s: &PrSnapshot| {
                    s.change.state == CrState::Open
                        && (s.change.target_branch == *base
                            || on_base.contains(&s.change.target_branch.as_str()))
                };
                let staying = members
                    .iter()
                    .filter(|(_, s)| s.as_ref().is_none_or(inside))
                    .count();
                let reached = members
                    .iter()
                    .any(|(_, s)| s.as_ref().is_none_or(|s| inside(s) && !s.change.draft));
                if staying >= 2 || reached {
                    return Ok(None);
                }
                format!(
                    "fewer than two of siblings {} are still on `{}`, the branch of open \
                     parent PR #{parent}",
                    prs.iter()
                        .map(|n| format!("#{n}"))
                        .collect::<Vec<_>>()
                        .join(", "),
                    base.replace('`', "")
                )
            }
            None => return Ok(None),
        };
        // Carried out: the thread names the lower PR and every other sibling targets its
        // branch (GitHub leaves those; it retargets only PRs on the parent's branch).
        let thread = self.order_thread(row.as_ref(), id).await?;
        let set: Vec<SetMember> = members
            .iter()
            .map(|(n, s)| SetMember {
                number: *n,
                snapshot: s.clone(),
                task: None,
                owner: None,
                stale: false,
            })
            .collect();
        let lower = stack_order::effective_lower(&thread, &set).and_then(|l| {
            members
                .iter()
                .find(|(n, _)| *n == l)
                .and_then(|(_, s)| s.clone())
        });
        let done = lower.is_some_and(|low| {
            members
                .iter()
                .filter(|(n, _)| *n != low.change.number)
                .all(|(_, s)| {
                    s.as_ref()
                        .is_some_and(|s| s.change.target_branch == low.change.source_branch)
                })
        });
        Ok(Some(stack_order::Orphan {
            task,
            parent,
            prs,
            done,
            why,
        }))
    }

    /// Whether `snap`, an upper PR of an answered round, is shown to contain the chosen lower
    /// PR's current head by an ancestry read: only when its stored commits were cut (a full
    /// list answers by itself, `stack_order::pushed`) and it does not target the lower yet.
    /// A definite answer is cached as a mark on the upper's head (rule
    /// `stack_order_contains:{lower head}`), so each pair of heads is read once.
    async fn rebased(
        &self,
        key: &PrKey,
        snap: &PrSnapshot,
        members: &[SetMember],
        ask: Option<&OrderAsk>,
        ancestry_pairs: &[(i64, i64)],
    ) -> StoreResult<bool> {
        let Some(ask) = ask.filter(|a| {
            a.status.is_some_and(|s| {
                !matches!(
                    s,
                    crate::domain::TaskStatus::Done | crate::domain::TaskStatus::Cancelled
                )
            })
        }) else {
            return Ok(false);
        };
        let Some(lower) =
            stack_order::effective_lower_with_ancestry(&ask.thread, members, ancestry_pairs)
        else {
            return Ok(false);
        };
        let Some(low) = members
            .iter()
            .find(|m| m.number == lower)
            .and_then(|m| m.snapshot.as_ref())
        else {
            return Ok(false);
        };
        if lower == snap.change.number
            || snap.change.commits_complete
            || snap.change.target_branch == low.change.source_branch
            || low.change.head_sha.is_empty()
            || stack_order::pushed(snap, low)
        {
            return Ok(false);
        }
        let rule = format!("{}{}", stack_order::CONTAINS_PREFIX, low.change.head_sha);
        let head = snap.change.head_sha.as_str();
        if let Some(m) = self
            .store
            .engine_marks(key)
            .await?
            .into_iter()
            .find(|m| m.rule == rule && m.head_sha == head)
        {
            return Ok(m.detail["contains"].as_bool() == Some(true));
        }
        let (Some(ancestry), Some(repo)) = (&self.ancestry, RepoRef::parse(&snap.repo.path)) else {
            return Ok(false);
        };
        let Some(contains) = ancestry.contains(&repo, &low.change.head_sha, head).await else {
            return Ok(false);
        };
        self.store
            .put_engine_mark(&crate::store::EngineMarkWrite {
                key,
                head_sha: head,
                rule: &rule,
                detail: &json!({ "contains": contains }),
                now: self.clock.now(),
            })
            .await?;
        Ok(contains)
    }

    /// GitHub may truncate a PR's commit list. Cache the ancestry of every sibling pair on
    /// the upper PR's head so loop detection and ordering use the commit graph even while
    /// baseRefName is stale.
    async fn ancestry_pairs(&self, members: &[SetMember]) -> StoreResult<Vec<(i64, i64)>> {
        let mut pairs = Vec::new();
        let (Some(ancestry), Some(repo)) = (
            self.ancestry.as_ref(),
            members
                .iter()
                .find_map(|m| m.snapshot.as_ref())
                .and_then(|s| RepoRef::parse(&s.repo.path)),
        ) else {
            return Ok(pairs);
        };
        for upper in members {
            let Some(upper_snap) = upper
                .snapshot
                .as_ref()
                .filter(|s| !s.change.commits_complete && !s.change.head_sha.is_empty())
            else {
                continue;
            };
            let key = upper_snap.key();
            let marks = self.store.engine_marks(&key).await?;
            for lower in members {
                let Some(lower_snap) = lower.snapshot.as_ref() else {
                    continue;
                };
                if upper.number == lower.number
                    || lower_snap.change.head_sha.is_empty()
                    || upper_snap
                        .change
                        .head_sha
                        .eq_ignore_ascii_case(&lower_snap.change.head_sha)
                    || stack_order::pushed(upper_snap, lower_snap)
                {
                    continue;
                }
                let rule = format!(
                    "{}{}",
                    stack_order::CONTAINS_PREFIX,
                    lower_snap.change.head_sha
                );
                let contains = if let Some(mark) = marks
                    .iter()
                    .find(|m| m.rule == rule && m.head_sha == upper_snap.change.head_sha)
                {
                    mark.detail["contains"].as_bool()
                } else {
                    let Some(result) = ancestry
                        .contains(
                            &repo,
                            &lower_snap.change.head_sha,
                            &upper_snap.change.head_sha,
                        )
                        .await
                    else {
                        continue;
                    };
                    self.store
                        .put_engine_mark(&crate::store::EngineMarkWrite {
                            key: &key,
                            head_sha: &upper_snap.change.head_sha,
                            rule: &rule,
                            detail: &json!({ "contains": result }),
                            now: self.clock.now(),
                        })
                        .await?;
                    Some(result)
                };
                if contains == Some(true) {
                    pairs.push((lower.number, upper.number));
                }
            }
        }
        Ok(pairs)
    }

    /// The system notes in `task`'s thread, as the comparator and the backfill read them.
    async fn system_notes(&self, task: crate::domain::TaskId) -> StoreResult<Vec<NoteSeen>> {
        Ok(self
            .store
            .task_thread(task)
            .await?
            .into_iter()
            .filter(|m| m.kind == MessageKind::System)
            .filter_map(|m| {
                m.subject.map(|subject| NoteSeen {
                    subject,
                    body: m.body,
                    at: m.created_at,
                })
            })
            .collect())
    }

    /// Decides, records and compares every in-flight PR with a snapshot. A failure on one PR
    /// is logged and the pass goes on.
    pub async fn run(&self) -> PassReport {
        self.pass(true).await
    }

    /// Backfills every in-flight PR's marks for the rules on the engine, acting on nothing
    /// (`backfill`); the engine runs it once at start.
    pub async fn backfill_all(&self) -> PassReport {
        self.pass(false).await
    }

    async fn pass(&self, act: bool) -> PassReport {
        let mut report = PassReport::default();
        self.rereads.lock().unwrap().clear();
        let mut in_flight = match self.store.delivery_in_flight().await {
            Ok(rows) => rows,
            Err(e) => {
                (self.log)(format!("engine: rule pass: {e}"));
                return report;
            }
        };
        // Tasks that just left the in-flight set are decided and compared a while longer.
        match self
            .store
            .delivery_settled(self.clock.now() - SETTLED_FOLLOW)
            .await
        {
            Ok(rows) => {
                for f in rows {
                    if !in_flight
                        .iter()
                        .any(|g| g.task.id == f.task.id && g.pr.url == f.pr.url)
                    {
                        in_flight.push(f);
                    }
                }
            }
            Err(e) => (self.log)(format!("engine: rule pass: settled tasks: {e}")),
        }
        for f in &in_flight {
            match self.one(f, &in_flight, &mut report, act).await {
                Ok(()) => {}
                Err(e) => (self.log)(format!(
                    "engine: rule pass {}#{}: {e}",
                    f.pr.repo,
                    f.pr.number.unwrap_or_default()
                )),
            }
        }
        if let Err(e) = self.sweep(&mut report).await {
            (self.log)(format!("engine: rule pass: sweep: {e}"));
        }
        report
    }

    /// One PR of the stack around the PR being decided, read for `auto_merge`'s gates: its
    /// snapshot, its marks and, when an in-flight task of `project` links it, that task.
    async fn candidate(
        &self,
        snapshot: PrSnapshot,
        all: &[InFlight],
        project: crate::domain::ProjectId,
        now: time::OffsetDateTime,
        source: super::local_review::Source,
    ) -> StoreResult<Candidate> {
        let key = snapshot.key();
        let row = all.iter().find(|g| {
            g.pr.number == Some(snapshot.change.number)
                && g.pr.repo.eq_ignore_ascii_case(&snapshot.repo.path)
                && g.task.project_id == project
        });
        let mut marks = self.store.engine_marks(&key).await?;
        marks.extend(super::local_review::stored_receipt_marks(&*self.store, &key, source).await?);
        let task = match row {
            Some(g) => {
                marks.extend(virtual_marks(&key, &g.pr, now));
                let live_children = self
                    .store
                    .children_of(&[g.task.id])
                    .await?
                    .iter()
                    .filter(|c| crate::store::LIVE_STATUSES.contains(&c.status))
                    .count();
                Some(TaskLink {
                    task_id: g.task.id.as_uuid(),
                    status: g.task.status,
                    stage: g.task.delivery_stage,
                    completed_at: None,
                    live_children,
                    // Read for auto-complete only; auto-merge's gates do not look at it.
                    expected_prs: g.task.expected_prs,
                    specs_pending: None,
                })
            }
            None => None,
        };
        let stale = self
            .max_snapshot_age
            .and_then(|max| stale_by(&snapshot, FieldSet::ALL, max, now).map(|age| (max, age)))
            .map(|(max, age)| {
                format!(
                    "PR #{}'s snapshot is {}m old, older than the {}m the pass allows",
                    snapshot.change.number,
                    age.whole_minutes(),
                    max.whole_minutes()
                )
            });
        Ok(Candidate {
            snapshot,
            marks,
            task,
            row_head: row.and_then(|g| g.pr.head_sha.clone()),
            stale,
        })
    }

    /// `auto_merge`'s context for `f`. Read only while `delivery.auto_merge` is not off, so
    /// a project without auto-merge costs no extra reads. The stack comes from the base chain
    /// (`parents`, and the open in-flight PRs whose base is the next head branch up); when
    /// registered forge stacks arrive (`PrSnapshot.stack`), they replace this walk here.
    async fn auto_merge_context(
        &self,
        f: &InFlight,
        all: &[InFlight],
        snap: &PrSnapshot,
        parents: &[PrSnapshot],
        settings: &crate::settings::Effective,
        now: time::OffsetDateTime,
    ) -> StoreResult<AutoMergeContext> {
        let project = f.task.project_id;
        let source = super::local_review::Source::from_word(settings.review_source());
        let mut below = Vec::new();
        for p in parents
            .iter()
            .take_while(|p| p.change.state == CrState::Open)
        {
            below.push(self.candidate(p.clone(), all, project, now, source).await?);
        }
        below.reverse();
        let mut above = Vec::new();
        let mut not_walked = None;
        let default = snap
            .change
            .default_branch
            .as_deref()
            .or(snap.main.as_ref().map(|m| m.branch.as_str()));
        if below.is_empty() {
            // The bottom PR (it targets the default branch) walks up its stack.
            if default == Some(snap.change.target_branch.as_str()) {
                let walk = stack_walk(
                    all,
                    &f.pr.repo,
                    &snap.change.source_branch,
                    snap.change.number,
                );
                for n in walk.prs {
                    let Some(child) = self.snapshot_of(&snap.key(), n).await? else {
                        break;
                    };
                    above.push(self.candidate(child, all, project, now, source).await?);
                }
            }
        } else {
            // A PR above the bottom is covered only when the bottom's own walk reaches it.
            let bottom = &below[0].snapshot;
            let walk = stack_walk(
                all,
                &f.pr.repo,
                &bottom.change.source_branch,
                bottom.change.number,
            );
            let wanted: Vec<i64> = below[1..]
                .iter()
                .map(|c| c.snapshot.change.number)
                .chain([snap.change.number])
                .collect();
            not_walked = walk_misses(&walk, &wanted, bottom.change.number);
        }
        Ok(AutoMergeContext {
            mode: Mode::from_word(settings.auto_merge()),
            tiers: settings.auto_merge_tiers(),
            release_prs: settings.auto_merge_release_prs(),
            approval_max_growth: settings.approval_max_growth(),
            paused: settings.auto_merge_paused(),
            row_head: f.pr.head_sha.clone(),
            below,
            above,
            not_walked,
            blocking_severity: settings.blocking_severity(),
        })
    }

    async fn one(
        &self,
        f: &InFlight,
        all: &[InFlight],
        report: &mut PassReport,
        act: bool,
    ) -> StoreResult<()> {
        let (Some(number), Some(repo)) = (f.pr.number, RepoRef::parse(&f.pr.repo)) else {
            return Ok(());
        };
        let key = ForgeRepo {
            forge: ForgeKind::Github,
            host: self.host.clone(),
            path: repo.to_string(),
        }
        .key(number);
        let Some(stored) = self.store.pr_snapshot(&key).await? else {
            return Ok(());
        };
        // The forge answered "not found" for it (deleted, or no longer visible): terminal
        // until a read finds it again, so its last snapshot is not acted on.
        if self
            .store
            .repo_prs_gone(&key.forge, &key.host, &key.repo_path)
            .await?
            .iter()
            .any(|(n, _)| *n == number)
        {
            return Ok(());
        }
        let source = stored
            .snapshot
            .get("source")
            .and_then(crate::store::Source::from_json);
        let snap = match PrSnapshot::from_stored(&stored) {
            Ok(s) => s,
            Err(e) => {
                (self.log)(format!("engine: snapshot {}#{number}: {e}", repo));
                return Ok(());
            }
        };
        // A webhook patched the snapshot after its full read (a read that kept a later
        // patch): the decisions say so with the patch path.
        let source = source.map(|mut s| {
            if auto_merge::patched_since_read(&snap) && !s.reads.contains(&ReadPath::Patch) {
                s.reads.push(ReadPath::Patch);
            }
            s
        });
        let now = self.clock.now();
        let needs = self
            .registry
            .rules()
            .iter()
            .fold(FieldSet::EMPTY, |n, r| n.union(r.needs()));
        if let Some(age) = self
            .max_snapshot_age
            .and_then(|max| stale_by(&snap, needs, max, now))
        {
            (self.log)(format!(
                "engine: rule pass {repo}#{number}: skipped, the snapshot is {}m old",
                age.whole_minutes()
            ));
            report.stale += 1;
            return Ok(());
        }
        let settings =
            crate::service::settings::effective_with_presets(&*self.store, Some(f.task.project_id))
                .await?;
        // shortcut: read per PR pass, like the settings above; cache per project if it shows
        // up in the pass timings.
        let mut extensions = (*self.extensions).clone();
        extensions.insert(
            super::decide::registry_rule::EXTENSION_KEY.to_string(),
            crate::service::registry::rules::project_rules(&*self.store, f.task.project_id).await?,
        );
        extensions.insert(
            super::decide::registry_rule::PROJECT_KEY.to_string(),
            serde_json::json!(f.task.project_id.as_uuid().to_string()),
        );
        // A zero cap means review requests are disabled. The review-round rule records that
        // setting as a skip, while auto-complete still checks for an eligible clean review.
        // `review.source = local`: the local reviewer answers, so Axle asks no one on GitHub.
        let max = if settings.review_request_as() == "none" || settings.review_source() == "local" {
            0
        } else {
            settings.review_max_rounds()
        };
        // The reviewer under this project's review settings (`review.reviewer_login`,
        // `review.request_message`).
        let configured = self.reviewer.configured(
            &crate::delivery::github::findings::ReviewerConfig::from_settings(&settings),
        );
        let reviewer: &dyn ReviewService = configured.as_deref().unwrap_or(&*self.reviewer);
        let events = self.store.task_events(f.task.id).await?;
        let stages = self.store.task_stages(f.task.id).await?;
        let stage = stages
            .iter()
            .map(|r| r.stage)
            .max()
            .max(f.task.delivery_stage);
        let mut delivery = DeliveryContext::of(&f.delivery);
        let label_policy = settings.pr_labels();
        delivery.label_names = label_policy["names"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_string())))
            .collect();
        delivery.risk_tier = super::risk_tiers::classify(
            &settings.auto_merge_tiers(),
            &snap.change.files,
            snap.change.files_complete,
        )
        .tier
        .as_str()
        .to_string();
        delivery.harness = match f.task.owner_agent_id {
            Some(agent) => self
                .store
                .get_agent(agent)
                .await?
                .map(|agent| agent.harness),
            None => None,
        };
        // Only an open PR's checklist is kept: a closed one reads nothing more.
        if snap.change.state == CrState::Open {
            let enabled = settings.pr_checklist();
            let receipts = if enabled {
                self.store
                    .list_review_receipts(
                        &key.repo_path,
                        snap.change.number,
                        Some(&snap.change.head_sha),
                    )
                    .await?
            } else {
                Vec::new()
            };
            // A step task without its own specs shows its direct parent's.
            let parent_events = match f.task.parent_id {
                Some(parent)
                    if enabled
                        && crate::service::specs::approved(&events)
                            .map(crate::service::specs::of)
                            .unwrap_or_default()
                            .is_empty() =>
                {
                    Some((parent, self.store.task_events(parent).await?))
                }
                _ => None,
            };
            delivery.checklist = super::decide::pr_checklist::facts(
                enabled,
                &events,
                f.task.id,
                &snap.change.head_sha,
                &receipts,
                parent_events.as_ref().map(|(id, e)| (*id, e.as_slice())),
            );
            // Validated when saved, so a value that does not read is only an older shape.
            delivery.checklist.items =
                serde_json::from_value(settings.pr_checklist_items()).unwrap_or_default();
        }
        let terminal = snap.change.state != CrState::Open;
        let mut marks = if terminal && snap.change.state == CrState::Merged {
            self.store.engine_marks(&key).await?
        } else {
            Vec::new()
        };
        let pending_auto_merge_audit = terminal
            && snap.change.state == CrState::Merged
            && marks.iter().rev().any(|mark| {
                mark.rule == super::decide::auto_merge::REQUEST_MARK_RULE
                    && mark.head_sha.eq_ignore_ascii_case(&snap.change.head_sha)
                    && mark
                        .detail
                        .get(super::decide::auto_merge::AUDITED)
                        .and_then(serde_json::Value::as_bool)
                        != Some(true)
            });
        // A terminal PR must stay linked until it closes its orphaned ordering round. A live
        // sibling may no longer reach a closed parent after GitHub retargets the chain.
        let terminal_stack_order = terminal
            && !self
                .orphaned_order_tasks_for_pr(&key, snap.change.number)
                .await?
                .is_empty();
        let stage = stage.or(f.task.delivery_stage);
        let next_stage = if snap.change.state == CrState::Merged {
            if stage.is_none_or(|s| s < crate::domain::DeliveryStage::Merged)
                && delivery.has(crate::domain::DeliveryStage::Merged)
            {
                Some("stage_merged")
            } else if delivery.has(crate::domain::DeliveryStage::Released)
                && stage.is_none_or(|s| s < crate::domain::DeliveryStage::Released)
            {
                Some("release_stage")
            } else if delivery.has(crate::domain::DeliveryStage::Deployed)
                && stage.is_none_or(|s| s < crate::domain::DeliveryStage::Deployed)
                && (!delivery.has(crate::domain::DeliveryStage::Released)
                    || stage.is_some_and(|s| s >= crate::domain::DeliveryStage::Released))
            {
                Some("deploy_stage")
            } else {
                None
            }
        } else {
            None
        };
        let has_terminal_rule = self
            .registry
            .rules()
            .iter()
            .any(|rule| rule.acts_on_terminal());
        // A stage action can write the task stage and fail before writing its signal. Keep
        // that stage rule active until its send ledger is finished, even after the task
        // reached its final stage and would normally leave the linked set.
        let mut stage_replays = HashSet::new();
        if terminal && self.live {
            for action in self
                .store
                .latest_engine_actions_for_task(f.task.id.as_uuid())
                .await?
            {
                if !matches!(
                    action.rule.as_str(),
                    "stage_merged" | "release_stage" | "deploy_stage"
                ) {
                    continue;
                }
                let Some(idempotency_key) = action.idempotency_key.as_deref() else {
                    continue;
                };
                let Some(send) = self.store.engine_send(idempotency_key).await? else {
                    continue;
                };
                // A send given up and recorded so stays quiet: the task is not picked again.
                if matches!(send.state, SendState::Sending | SendState::Failed)
                    && !super::execute::gave_up_recorded(&send, &action)
                {
                    stage_replays.insert(action.rule);
                }
            }
        }
        // A parent with live children is neither auto-completed nor retargeted. Open PRs
        // also need this read for both rules; terminal PRs need it when either can run.
        let terminal_auto_complete = settings.auto_complete()
            && matches!(
                f.task.status,
                crate::domain::TaskStatus::Claimed | crate::domain::TaskStatus::Blocked
            );
        let record_later_releases = snap.change.state == CrState::Merged
            && delivery.has(crate::domain::DeliveryStage::Released)
            && delivery.has(crate::domain::DeliveryStage::Deployed)
            && stage.is_some_and(|s| {
                s >= crate::domain::DeliveryStage::Released
                    && s < crate::domain::DeliveryStage::Deployed
            })
            && matches!(
                delivery.release_source,
                crate::domain::ReleaseSource::GithubReleases
                    | crate::domain::ReleaseSource::GithubTags
            );
        let live_children = if !terminal || settings.retarget_stacked() || terminal_auto_complete {
            self.store
                .children_of(&[f.task.id])
                .await?
                .iter()
                .filter(|c| crate::store::LIVE_STATUSES.contains(&c.status))
                .count()
        } else {
            0
        };
        if terminal
            && next_stage.is_none()
            && stage_replays.is_empty()
            && !terminal_stack_order
            && !pending_auto_merge_audit
            && !has_terminal_rule
            && !terminal_auto_complete
            && !(settings.retarget_stacked() && live_children > 0)
        {
            return Ok(());
        }
        let registry = if terminal {
            let mut selected = RuleRegistry::new();
            for rule in self.registry.rules() {
                let id = rule.id();
                let active = has_terminal_rule && rule.acts_on_terminal()
                    || Some(id) == next_stage
                    || stage_replays.contains(id)
                    || (id == "release_stage" && record_later_releases)
                    || (id == "auto_merge" && pending_auto_merge_audit)
                    || (id == "stack_order" && terminal_stack_order)
                    || (id == "auto_complete" && terminal_auto_complete)
                    || (id == "stack_retarget" && settings.retarget_stacked() && live_children > 0);
                if active {
                    selected
                        .register(rule.clone())
                        .expect("registered rule ids are unique");
                }
            }
            Arc::new(selected)
        } else {
            self.registry.clone()
        };
        let completed_at = events
            .iter()
            .rev()
            // A task may be completed before its PR is linked. Linking a numbered PR
            // later starts delivery tracking, so its unresolved-review check needs the
            // original completion time too, even though the Done event did not start
            // delivery itself.
            .find(|e| e.kind == TaskEventKind::Done)
            .map(|e| e.at);
        let terminal_done_at = events
            .iter()
            .rev()
            .find(|e| matches!(e.kind, TaskEventKind::Done | TaskEventKind::Delivered))
            .filter(|e| {
                e.kind == TaskEventKind::Delivered || !crate::store::completes_into_delivering(e)
            })
            .map(|e| e.at);
        let local_source = super::local_review::Source::from_word(settings.review_source());
        let stack = self
            .stack(f, &key, now, terminal_done_at, local_source)
            .await?;
        let Parents {
            prs: parents,
            unlinked: unlinked_parents,
            unread: unread_bases,
        } = self
            .parents(
                &repo,
                &snap,
                f.pr.stacked_on.map(|(_, p)| p),
                MAX_STACK_PARENTS,
            )
            .await?;
        let (siblings, unlinked_siblings) = self
            .siblings(&repo, &snap, &parents, &unlinked_parents)
            .await?;
        let stack_members = self.stack_members(&snap).await?;
        let stack_order = self
            .stack_order(
                &repo,
                &snap,
                &parents,
                &siblings,
                &unlinked_siblings,
                &settings,
            )
            .await?;
        let credential = self.write_key(&repo).await;
        if !terminal || snap.change.state != CrState::Merged {
            marks = self.store.engine_marks(&key).await?;
        }
        marks.extend(virtual_marks(&key, &f.pr, now));
        record_review_carry(
            &*self.store,
            &key,
            &snap,
            reviewer,
            &mut marks,
            now,
            &self.log,
        )
        .await;
        super::local_review::record(
            &*self.store,
            &key,
            f.task.id,
            &snap,
            &super::local_review::Settings {
                source: super::local_review::Source::from_word(settings.review_source()),
                local_reviewer: settings.review_local_reviewer(),
                wait: settings.review_first_round_wait(),
            },
            reviewer,
            &mut marks,
            self.live,
            now,
            &self.log,
        )
        .await;
        let task_id: Uuid = f.task.id.as_uuid();
        let mode = Mode::from_word(settings.auto_merge());
        // Off, the context is read only for a PR the owner asked to merge (`owner_merge`).
        let auto_merge_ctx = if mode == Mode::Off && super::owner_merge::requested(&marks).is_none()
        {
            None
        } else {
            Some(
                self.auto_merge_context(f, all, &snap, &parents, &settings, now)
                    .await?,
            )
        };
        // Auto-complete's clean-stack branch waits on the approved specs at the PR's head:
        // read only when it could complete this task (a merge is never gated).
        let specs_pending = if settings.auto_complete()
            && f.task.status == crate::domain::TaskStatus::Claimed
            && snap.change.state == CrState::Open
        {
            let approved = crate::service::specs::approved(&events)
                .map(crate::service::specs::of)
                .unwrap_or_default();
            if approved.is_empty() {
                None
            } else {
                let head = snap.change.head_sha.to_ascii_lowercase();
                let check = self.store.latest_check(f.task.id, &head).await?;
                crate::service::specs::pending(
                    &crate::service::specs::outcomes(
                        &approved,
                        &crate::domain::short_id(f.task.id),
                        check.as_ref(),
                    ),
                    &head,
                )
            }
        } else {
            None
        };
        let ctx = RuleContext {
            task: Some(TaskLink {
                task_id,
                status: f.task.status,
                stage,
                completed_at,
                live_children,
                expected_prs: f.task.expected_prs,
                specs_pending,
            }),
            review_max_rounds: max,
            review_blocking_severity: settings.blocking_severity(),
            review_timeout: REVIEW_REQUEST_TIMEOUT,
            first_round_wait: settings.review_first_round_wait(),
            can_write: credential.is_some(),
            reviewer,
            auto_complete: settings.auto_complete(),
            retarget_stacked: settings.retarget_stacked(),
            register_stacks: settings.register_stacks(),
            stack: &stack,
            parents: &parents,
            unlinked_parents: &unlinked_parents,
            unread_bases: &unread_bases,
            siblings: &siblings,
            unlinked_siblings: &unlinked_siblings,
            stack_members: &stack_members,
            delivery: &delivery,
            extensions: &extensions,
            auto_merge: auto_merge_ctx.as_ref().unwrap_or(auto_merge::off()),
            stack_order: &stack_order,
        };
        let decisions = narrow_auto_complete(decide(&registry, &snap, &marks, &ctx, now), || {
            self.lifecycle.may_auto_complete(&f.task, &snap)
        });
        // A rule waiting for a read: each PR the rules read (this one included) whose
        // snapshot has a stale field, or that a webhook patched since its full read (what
        // auto-merge waits for). An auto-merge candidate a webhook patched blocks the merge
        // until it is read in full, whatever the decisions.
        let waits = decisions.iter().any(Decision::waits_for_read);
        let mut keys: Vec<PrKey> = Vec::new();
        let wanted = std::iter::once(&snap)
            .chain(ctx.snapshots())
            .filter(|o| waits && (!o.stale.is_empty() || auto_merge::patched_since_read(o)))
            .chain(
                ctx.auto_merge
                    .below
                    .iter()
                    .chain(&ctx.auto_merge.above)
                    .map(|c| &c.snapshot)
                    .filter(|o| auto_merge::patched_since_read(o)),
            );
        for o in wanted {
            let k = o.key();
            if !keys.contains(&k) {
                keys.push(k);
            }
        }
        for k in &keys {
            super::queue::enqueue_read(&*self.store, k, now).await?;
        }
        if !keys.is_empty() {
            (self.log)(format!(
                "engine: rule pass {repo}#{number}: queued {} read(s) the rules wait for",
                keys.len()
            ));
        }
        let head = snap.change.head_sha.as_str();
        let owners: HashMap<String, Owner> = if self.live {
            registry
                .rules()
                .iter()
                .map(|r| (r.id().to_string(), owner(&settings, r.id())))
                .collect()
        } else {
            HashMap::new()
        };
        let on_engine = self.executor.is_live() && owners.values().any(|o| *o == Owner::Engine);
        if on_engine {
            let mut notes = self.system_notes(f.task.id).await?;
            notes.extend(cap_comment(&snap, reviewer));
            let evidence = OldEvidence {
                repo: &f.pr.repo,
                number,
                head,
                marks: &f.pr.review_marks,
                notes: &notes,
                events: &events,
                stages: &stages,
                merge_sha: snap.change.merge_commit_sha.as_deref(),
                since: time::OffsetDateTime::UNIX_EPOCH,
            };
            let owner = |r: &str| owners.get(r).copied().unwrap_or(Owner::Shadow);
            let done = backfill(
                &*self.store,
                &BackfillPr {
                    key: &key,
                    task_id,
                    pr: &f.pr,
                    snapshot: &snap,
                    decisions: &decisions,
                    owner: &owner,
                    evidence: &evidence,
                    now,
                },
            )
            .await?;
            report.backfilled += done.marks + done.seeded;
        }
        if !act {
            return Ok(());
        }
        let live = LivePr {
            project: f.task.project_id,
            owners: &owners,
            task: &f.task,
            pr: &f.pr,
            snapshot: &snap,
            review_max_rounds: max,
            merge_queue_attempts: settings.merge_queue_attempts(),
        };
        self.executor
            .run(
                &PrDecisions {
                    key: &key,
                    head_sha: head,
                    task_id: Some(task_id),
                    credential: credential.as_deref(),
                    decisions: &decisions,
                    snapshot_taken_at: Some(snap.taken_at),
                    source: source.as_ref(),
                },
                self.live.then_some(&live),
                now,
            )
            .await?;
        report.prs += 1;
        report.decisions += decisions.len();

        let mut notes = self.system_notes(f.task.id).await?;
        notes.extend(cap_comment(&snap, reviewer));
        let merged_sha = landing_evidence(
            &stages,
            stack_landing(&snap, &parents, &stack).and_then(|l| l.sha),
            snap.change.merge_commit_sha.as_deref(),
        );
        // Only rules recorded in shadow are compared; there is no other system to compare the
        // engine's own actions with.
        for rule in self
            .registry
            .rules()
            .iter()
            .map(|r| RuleId(r.id()))
            .filter(|r| owners.get(r.as_str()) != Some(&Owner::Engine))
        {
            let rows = self
                .store
                .list_engine_actions(&EngineActionFilter {
                    repo_path: Some(key.repo_path.clone()),
                    number: Some(number),
                    head_sha: Some(head.to_string()),
                    rule: Some(rule.as_str().to_string()),
                    task_id: Some(task_id),
                    ..EngineActionFilter::default()
                })
                .await?;
            let rows: Vec<_> = rows
                .into_iter()
                .filter(|r| r.key.forge == key.forge && r.key.host == key.host)
                .collect();
            let ev = OldEvidence {
                repo: &f.pr.repo,
                number,
                head,
                marks: &f.pr.review_marks,
                notes: &notes,
                events: &events,
                stages: &stages,
                merge_sha: merged_sha.as_deref(),
                since: now,
            };
            self.compare(&key, task_id, rule, rows, &ev, None, now, report)
                .await?;
        }
        Ok(())
    }

    /// Compares one (PR, head, rule)'s decision rows with the old poller's evidence `ev`
    /// (its `since` is set here) and writes the diff once it has a verdict. `auto_complete`
    /// compares its completion and its reopen apart. With `skip`, a diff already written
    /// for the (PR, head, diff rule, task) is left alone.
    #[allow(clippy::too_many_arguments)]
    async fn compare(
        &self,
        key: &PrKey,
        task_id: Uuid,
        rule: RuleId,
        rows: Vec<EngineAction>,
        ev: &OldEvidence<'_>,
        skip: Option<&HashSet<(PrKey, String, String, Uuid)>>,
        now: time::OffsetDateTime,
        report: &mut PassReport,
    ) -> StoreResult<()> {
        let evidence = |since: time::OffsetDateTime| OldEvidence { since, ..*ev };
        let head = ev.head;
        // (diff key, engine side, old side) per comparison; `auto_complete` compares its
        // completion and its reopen apart, each with the old poller's matching event.
        let mut comparisons: Vec<(&str, EngineSide, Option<OldSide>)> = Vec::new();
        if rule == RuleId::AUTO_COMPLETE {
            let (completion, reopens) = split_lifecycle(rows);
            let first_completion = completion
                .iter()
                .filter(|r| r.decision == DecisionKind::Action)
                .map(|r| r.first_seen_at)
                .min();
            if let Some(e) = engine_side(&completion) {
                let ev = evidence(e.first_seen - SHADOW_WINDOW);
                comparisons.push((rule.as_str(), e, old_side(rule, &ev)));
            }
            if let Some(e) = engine_reopen_side(&completion, &reopens) {
                let ev = evidence(e.first_seen - SHADOW_WINDOW);
                let o = old_reopen_side(&ev, old_completed_at(&ev).or(first_completion));
                // Neither side reopened: nothing to compare.
                if e.acted || o.acted {
                    comparisons.push((AUTO_COMPLETE_REOPEN, e, Some(o)));
                }
            }
        } else if let Some(e) = engine_side(&rows) {
            let ev = evidence(e.first_seen - SHADOW_WINDOW);
            comparisons.push((rule.as_str(), e, old_side(rule, &ev)));
        }
        for (diff_rule, e, old) in comparisons {
            if skip.is_some_and(|d| {
                d.contains(&(
                    key.clone(),
                    head.to_string(),
                    diff_rule.to_string(),
                    task_id,
                ))
            }) {
                continue;
            }
            let (v, old_reason, old_kind) = match old {
                Some(o) => match verdict(&e, &o, now) {
                    Some(v) => (v, o.reason, o.kind),
                    None => continue,
                },
                // A rule the old poller does not have: its actions are engine-only, its
                // skips are not compared.
                // Embedder rules have no legacy counterpart; their decisions are not useful
                // shadow comparisons. Built-in rules can still produce engine-only rows.
                None if builtin(diff_rule) && (e.decision == DecisionKind::Action || e.acted) => {
                    (ShadowVerdict::EngineOnly, NO_LEGACY.to_string(), None)
                }
                None => continue,
            };
            self.store
                .upsert_shadow_diff(&ShadowDiffWrite {
                    key,
                    head_sha: head,
                    rule: diff_rule,
                    task_id: Some(task_id),
                    verdict: v,
                    engine_decision: e.decision,
                    engine_reason: &e.reason,
                    old_reason: &old_reason,
                    engine_kind: e.kind.as_deref(),
                    old_kind,
                    engine_action_id: e.action_id,
                    now,
                })
                .await?;
            report.diffs += 1;
        }
        Ok(())
    }

    /// Closes the comparisons the per-PR pass no longer reaches: a (PR, head, rule) whose
    /// head was replaced, or whose task left the in-flight set, inside the window. Each
    /// recent decision group (the newest `ENGINE_LIST_MAX` rows) without a shadow diff is
    /// compared once its window ran out, against the task's notes, events, stages and PR
    /// row as they are now (what the old poller wrote for that head is still there).
    async fn sweep(&self, report: &mut PassReport) -> StoreResult<()> {
        let now = self.clock.now();
        let rows = self
            .store
            .list_engine_actions(&EngineActionFilter {
                limit: ENGINE_LIST_MAX,
                ..EngineActionFilter::default()
            })
            .await?;
        let diffs: HashSet<(PrKey, String, String, Uuid)> = self
            .store
            .list_shadow_diffs(&ShadowDiffFilter {
                limit: ENGINE_LIST_MAX,
                ..ShadowDiffFilter::default()
            })
            .await?
            .into_iter()
            .filter_map(|d| Some((d.key, d.head_sha, d.rule, d.task_id?)))
            .collect();
        type Group = (PrKey, String, String, Uuid);
        let mut groups: HashMap<Group, Vec<EngineAction>> = HashMap::new();
        for r in rows {
            let Some(task) = r.task_id else { continue };
            if r.key.host != self.host {
                continue;
            }
            groups
                .entry((r.key.clone(), r.head_sha.clone(), r.rule.clone(), task))
                .or_default()
                .push(r);
        }
        for ((key, head, rule, task), rows) in groups {
            // Every comparison of the group has its diff already: nothing to close. A
            // lifecycle rule has a key per comparison (`auto_complete`'s completion and its
            // reopen), each checked on its own; `compare` skips the ones written.
            // (A reopen can be the old poller's alone, so `auto_complete` is skipped only with
            // both diffs.)
            let has = |r: &str| diffs.contains(&(key.clone(), head.clone(), r.to_string(), task));
            if has(&rule) && (rule != RuleId::AUTO_COMPLETE.as_str() || has(AUTO_COMPLETE_REOPEN)) {
                continue;
            }
            let Some(rule) = self
                .registry
                .rules()
                .iter()
                .map(|r| RuleId(r.id()))
                .find(|r| r.as_str() == rule)
            else {
                continue;
            };
            // Only a window that ran out: a live one is the per-PR pass's.
            let Some(e) = engine_side(&rows) else {
                continue;
            };
            if now < e.acted_at.unwrap_or(e.first_seen) + SHADOW_WINDOW {
                continue;
            }
            let task_id = crate::domain::TaskId::from(task);
            let Some(pr) = self
                .store
                .task_prs(&[task_id])
                .await?
                .into_iter()
                .find(|p| {
                    p.number == Some(key.number)
                        && RepoRef::parse(&p.repo).is_some_and(|r| r.to_string() == key.repo_path)
                })
            else {
                continue;
            };
            // As in the per-PR pass, only a rule recorded in shadow is compared: the engine's
            // own actions have no other system to be compared with.
            if self.live {
                let settings =
                    crate::service::settings::effective(&*self.store, Some(pr.project_id)).await?;
                if owner(&settings, rule.as_str()) == Owner::Engine {
                    continue;
                }
            }
            let mut notes = self.system_notes(task_id).await?;
            if let Some(snap) = self
                .store
                .pr_snapshot(&key)
                .await?
                .and_then(|s| PrSnapshot::from_stored(&s).ok())
            {
                notes.extend(cap_comment(&snap, &*self.reviewer));
            }
            let events = self.store.task_events(task_id).await?;
            let stages = self.store.task_stages(task_id).await?;
            let merged_sha = landing_evidence(&stages, None, pr.merge_commit_sha.as_deref());
            let ev = OldEvidence {
                repo: &pr.repo,
                number: key.number,
                head: &head,
                marks: &pr.review_marks,
                notes: &notes,
                events: &events,
                stages: &stages,
                merge_sha: merged_sha.as_deref(),
                since: now,
            };
            self.compare(&key, task, rule, rows, &ev, Some(&diffs), now, report)
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod landing_evidence_tests {
    use super::landing_evidence;
    use crate::domain::{DeliveryStage, TaskId, TaskStageRow};

    #[test]
    fn merged_evidence_names_the_stack_landing_not_the_followers_own_merge() {
        // A follower merged into its parent's branch as c0ffee01; the stack landed on main as
        // 1a2d1a2d. The old poller's merged completion names 1a2d1a2d.
        assert_eq!(
            landing_evidence(&[], Some("1a2d1a2d".into()), Some("c0ffee01")).as_deref(),
            Some("1a2d1a2d")
        );
        // The Merged stage's recorded commit wins (it is what the poller completed with).
        let merged = TaskStageRow {
            task_id: TaskId::new(),
            stage: DeliveryStage::Merged,
            reached_at: time::macros::datetime!(2026-12-09 10:00 UTC),
            implied: false,
            signal_id: None,
            detail: Some(serde_json::json!({ "sha": "5ta6e000" })),
        };
        assert_eq!(
            landing_evidence(&[merged], Some("1a2d1a2d".into()), Some("c0ffee01")).as_deref(),
            Some("5ta6e000")
        );
        // Nothing else known: the PR's own merge.
        assert_eq!(
            landing_evidence(&[], None, Some("c0ffee01")).as_deref(),
            Some("c0ffee01")
        );
    }
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;
    use crate::domain::{
        CiState, PrLinkedBy, PrState, ProjectId, ReviewMarks, ReviewState, TaskId,
    };

    #[test]
    fn a_policy_only_narrows_auto_complete() {
        use crate::delivery::engine::decide::{Action, ActionKind, Decision, RuleId};
        let complete = Decision::Act(Action {
            rule: RuleId::AUTO_COMPLETE,
            idempotency_key: "auto_complete:t:clean@h".into(),
            reason: "clean".into(),
            kind: ActionKind::CompleteClean {
                prs: vec![7],
                heads: vec!["h".into()],
                repos: vec!["acme/web".into()],
            },
        });
        let reopen = Decision::Act(Action {
            rule: RuleId::AUTO_COMPLETE,
            idempotency_key: "auto_complete:t:reopen@h:1".into(),
            reason: "findings".into(),
            kind: ActionKind::ReopenTask(crate::delivery::engine::decide::ReopenFindings {
                threads: 1,
                ..Default::default()
            }),
        });
        let skip = Decision::skip(RuleId::AUTO_COMPLETE, "not clean");
        let all = vec![complete.clone(), reopen.clone(), skip.clone()];
        assert_eq!(narrow_auto_complete(all.clone(), || true), all);
        let held = narrow_auto_complete(all, || false);
        assert!(
            matches!(&held[0], Decision::Skip { reason, .. } if reason.contains("lifecycle policy"))
        );
        assert_eq!(held[1], reopen, "a reopen is not a completion");
        assert_eq!(held[2], skip, "a skip is never widened");
    }

    #[test]
    fn virtual_marks_carry_the_old_pollers_requested_head() {
        // The old poller's `requested_head` becomes a request mark for that head (no time),
        // so a request whose comment is past the conversation read still counts as pending.
        let now = datetime!(2026-12-09 12:00 UTC);
        let key = PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: "acme/web".into(),
            number: 7,
        };
        let mut pr = TaskPr {
            task_id: TaskId::new(),
            project_id: ProjectId::new(),
            repo: "acme/web".into(),
            number: Some(7),
            url: "https://github.com/acme/web/pull/7".into(),
            linked_by: PrLinkedBy::Agent,
            head_ref: None,
            base_ref: Some("main".into()),
            head_sha: Some("aaaaaaaa1".into()),
            title: None,
            state: PrState::Open,
            merged_at: None,
            merge_commit_sha: None,
            ci_state: CiState::Passing,
            ci_failing: Vec::new(),
            checked_at: None,
            mergeable: None,
            review_state: ReviewState::Commented,
            review_comment_cursor: 0,
            review_cursor: 0,
            review_rounds: 1,
            review_marks: ReviewMarks {
                requested_head: Some("aaaaaaaa1".into()),
                ..Default::default()
            },
            linked_at: now,
            position: 1,
            of: 1,
            stacked_on: None,
            restack_sha: None,
            default_branch: None,
            ci_failing_since: None,
            closed_at: None,
            merge_queue: None,
        };
        let marks = virtual_marks(&key, &pr, now);
        assert_eq!(marks.len(), 1, "{marks:?}");
        assert_eq!(marks[0].head_sha, "aaaaaaaa1");
        assert_eq!(marks[0].detail, json!({ REQUESTED_HEAD: "aaaaaaaa1" }));
        pr.review_marks.requested_head = None;
        assert!(virtual_marks(&key, &pr, now).is_empty());
    }
}
