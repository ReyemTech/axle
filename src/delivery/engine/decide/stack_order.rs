//! `stack_order`: two or more open PRs that target the same open parent PR's branch (a
//! **sibling set**) cannot share a linear GitHub stack, so `stack_register` skips them. This
//! rule gets them ordered (spec `docs/superpowers/specs/2026-12-13-engine-stacks-design.md`,
//! phase 3, as amended by the owner's plan):
//!
//! 1. **Ask.** One small task, "Order stack: #A and #B on <branch>", related to the parent
//!    PR's task (never its child: a last child closing would step that task to review),
//!    whose body holds the facts (each PR's changed files and their overlap, CI and
//!    open review findings, and a recommendation: the lowest-numbered clean PR at the bottom,
//!    else the lowest number). The question is posted in its thread with one quick reply per
//!    sibling, exactly "#A at the bottom", "#B at the bottom", …, addressed to the
//!    **coordinator**: the live agent holding the parent PR's task, else the owner of the
//!    parent task the siblings' tasks share, else the human (a quick-reply question addressed
//!    to the human is a Needs you card).
//!
//!    The link is an engine mark on the **parent PR**, rule
//!    `stack_order:{repo}:{parent}:{a,b,…}` (sorted sibling numbers, [`mark_rule`]) under the
//!    head [`MARK_HEAD`], detail `{"task", "coordinator", "escalated_at"}`. A mark is unique per
//!    (PR, head, rule), and the effect writes it only after looking for it under the
//!    executor's per-repository lock, so one sibling set gets one ordering task whichever
//!    sibling's pass asks first, across passes and restarts (a lost attempt that created the
//!    task but not the mark finds the task again by its title under the parent task).
//!
//! 2. **Answer.** The engine reads the ordering task's thread: the newest message that is not
//!    the engine's own (`MessageKind::System`) and names exactly one sibling as "#N at the
//!    bottom" (any case, any whitespace) is the decision: a quick-reply click, or the
//!    coordinator agent posting it with `task_post`. A number outside the set is ignored.
//!    Once part of the order is carried out (an upper PR targets the lower PR's branch), a
//!    newer answer naming another bottom is refused: reversing in place would make the
//!    branches depend on each other in a loop. The coordinator is told once
//!    ([`LOCKED_NOTE`]) how to move the PRs back first, and the earlier order goes on.
//!
//! 3. **Execute.** For each upper PR U (every sibling but the chosen lower L), U's own pass
//!    wakes U's task owner (the coordinator when it holds U's task, which is the same agent;
//!    the coordinator, agent or human, when U's task has no owner: addressed to it in the
//!    ordering task's thread unless it created U's task) with the exact commands
//!    `git rebase --onto origin/<lower> origin/<parent> <upper>` and
//!    `git push --force-with-lease`, once per (ordering task, U, L, L's head: a push to L asks
//!    again). Once U's head is shown to contain L's head (its stored commits hold it, or, when
//!    GitHub cut that list, a cached ancestry check, [`SiblingSet::rebased`]), the engine
//!    retargets U onto L's branch (`RetargetStackOrder`, the same `GithubClient::retarget`
//!    call `stack_retarget` uses), or, without a write credential, tells the owner (with no
//!    owner, the coordinator, the same way) the `gh pr edit` command. `stack_register` then stacks U above L on its next pass.
//!
//! 4. **Complete.** The ordering task is marked done once every upper PR targets L's branch
//!    and, with one upper, GitHub shows it in an open stack right above L. (With three or
//!    more siblings the uppers then share L's branch: a new sibling set, and a new round.)
//!    While another open PR outside the round also targets the parent's branch (it joined
//!    mid-round), that stack cannot be registered, so the retarget alone completes the
//!    round, and the new set on the parent's branch is asked next. Without a write
//!    credential the retarget alone completes it too: registering the stack is then
//!    `stack_register`'s own command note, outside this round.
//!    A set that breaks before that (the parent or a sibling merged or closed) cancels it.
//!    When the parent PR merges or closes, GitHub retargets the siblings, so their chain no
//!    longer reaches its mark: the ask also leaves a pointer mark ([`MEMBER_HEAD`]) on each
//!    sibling, and any pass of the parent or a sibling, open or closed, finds the round
//!    through it ([`Orphan`]) and closes it: done when every upper targets the chosen lower's
//!    branch, else cancelled.
//!
//! 5. **Stall.** No answer `needs_you.escalate_after_hours` after the ask while the
//!    coordinator is an agent: the question is posted again to the human with the same quick
//!    replies (a Needs you card), once (`escalated_at` on the mark).
//!
//! **Drafts.** A draft cannot merge first, so it goes above every ready (non-draft) sibling:
//! the question offers only the ready siblings as quick replies (and recommends among
//! them). With exactly one ready sibling, nothing is asked: the ordering task is created
//! with the engine's own decision posted as its answer, "#N at the bottom (decided by Axle:
//! the others are drafts)" ([`DECIDED_NOTE`], which [`answer`] reads although the engine
//! wrote it; a later "#N at the bottom" post still replaces it, under the same lock), and
//! the order is carried out as for an answer. Every sibling a draft: nothing is asked. Two
//! or more drafts end up sharing the bottom PR's branch and are ordered by a later round.
//! A draft's own pass skips ("PR is a draft") until a round holding it is open; from then
//! on it carries out its part (rebase, retarget) like any upper PR. With a draft upper, or a
//! draft bottom the owner chose with "#N at the bottom" (the choice is honoured), the
//! retarget alone completes the round: `stack_register` stacks it once it is ready. A draft
//! that becomes ready mid-round changes nothing: it stays an upper PR of the order in effect.
//!
//! With `delivery.register_stacks` off it skips. The rule is pure: everything it reads is in [`StackOrderContext`], which
//! the rule pass fills (`RulePass::stack_order`).

use time::OffsetDateTime;
use uuid::Uuid;

use super::{
    Action, ActionKind, Decision, RuleContext, RuleId, findings_note, open_skip, pr_label,
};
use crate::delivery::engine::model::{CheckRollup, CrState, PrSnapshot};
use crate::domain::TaskStatus;
use crate::store::EngineMark;

pub struct StackOrder;

/// The start of every ordering mark's rule.
pub const MARK_PREFIX: &str = "stack_order:";
/// The head an ordering mark is stored under: it is about the parent PR's branch, not one of
/// its commits.
pub const MARK_HEAD: &str = "stack_order";
/// The head of the pointer mark the ask leaves on each sibling, under the same rule as the
/// ordering mark: it finds the round once the sibling's chain no longer reaches the parent.
pub const MEMBER_HEAD: &str = "stack_order_member";
/// The rule prefix of a cached ancestry check on an upper PR's head: rule
/// `stack_order_contains:{lower head}`, detail `{"contains": bool}`.
pub const CONTAINS_PREFIX: &str = "stack_order_contains:";
/// The ordering task's id (a UUID string).
pub const MARK_TASK: &str = "task";
/// The coordinator agent the question was addressed to (a UUID string, or null: the human).
pub const MARK_COORDINATOR: &str = "coordinator";
/// When the unanswered question was escalated to the human (RFC 3339), once.
pub const MARK_ESCALATED_AT: &str = "escalated_at";
/// When the question was asked (RFC 3339): the mark's `created_at` is kept when a later
/// round replaces the mark, so the stall is timed from this.
pub const MARK_ASKED_AT: &str = "asked_at";
/// Set (true) once the engine closed the ordering task (order in place, or the set broke): a
/// sibling set that forms again later is a new arrangement and is asked again. A task the
/// coordinator or the human closed by hand leaves no `closed`, so it is not asked again.
/// Written only after the close succeeded.
pub const MARK_CLOSED: &str = "closed";
/// Set (true) just before the engine closes the ordering task: a retry that finds the task
/// closed already (the flag write after the close was lost) then writes `closed`.
pub const MARK_CLOSING: &str = "closing";
/// The start of the note that refuses a changed bottom while the earlier order is partly
/// carried out; the rule reads it back, so it is posted once per answer.
pub const LOCKED_NOTE: &str = "The stack order is already being carried out";
/// What marks the engine's own decision in the ordering task's thread: posted (as
/// [`decided_answer`]) when exactly one sibling is not a draft, and read back as the answer
/// although the engine wrote it.
pub const DECIDED_NOTE: &str = "(decided by Axle: the others are drafts)";
/// The quick replies a question carries at most (the UI's limit); any sibling can still be
/// named in a post.
pub const MAX_OPTIONS: usize = 4;
/// Changed files a PR's line in the facts names at most.
const MAX_FILES: usize = 10;

/// The rule of the ordering mark of the sibling set `prs` (any order) on `parent`'s branch in
/// `repo_path`.
pub fn mark_rule(repo_path: &str, parent: i64, prs: &[i64]) -> String {
    let mut prs = prs.to_vec();
    prs.sort_unstable();
    prs.dedup();
    format!("{MARK_PREFIX}{repo_path}:{parent}:{}", list(&prs))
}

/// `(repo_path, parent, prs)` of an ordering mark's rule.
pub fn parse_mark_rule(rule: &str) -> Option<(&str, i64, Vec<i64>)> {
    let rest = rule.strip_prefix(MARK_PREFIX)?;
    let (rest, prs) = rest.rsplit_once(':')?;
    let (repo, parent) = rest.rsplit_once(':')?;
    let parent = parent.parse().ok()?;
    let prs: Vec<i64> = prs
        .split(',')
        .map(|n| n.parse().ok())
        .collect::<Option<_>>()?;
    (prs.len() >= 2).then_some((repo, parent, prs))
}

/// The ordering task's title: "Order stack: #A and #B on <branch>", "#A, #B and #C" for three.
pub fn title(prs: &[i64], branch: &str) -> String {
    let named: Vec<String> = prs.iter().map(|n| format!("#{n}")).collect();
    let joined = match named.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
        None => String::new(),
    };
    format!("Order stack: {joined} on {}", branch.replace('`', ""))
}

/// The quick replies: one per sibling (the first `MAX_OPTIONS`).
pub fn options(prs: &[i64]) -> Vec<String> {
    prs.iter()
        .take(MAX_OPTIONS)
        .map(|n| format!("#{n} at the bottom"))
        .collect()
}

/// The engine's own answer when `lower` is the one sibling that is not a draft.
pub fn decided_answer(lower: i64) -> String {
    format!(
        "#{lower} at the bottom {DECIDED_NOTE}. A draft cannot merge first, so it goes above \
         every ready PR. Post \"#N at the bottom\" in this thread to change it."
    )
}

fn list(prs: &[i64]) -> String {
    prs.iter()
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

fn hashes(prs: &[i64]) -> String {
    prs.iter()
        .map(|n| format!("#{n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// What `stack_order` reads besides the snapshot: the sibling sets the PR is in.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StackOrderContext {
    pub sets: Vec<SiblingSet>,
    /// Open ordering tasks the live chain no longer reaches, found through the PR's own
    /// marks (as the parent, or the pointer it holds as a sibling) on any pass, open or
    /// closed: the parent PR merged or closed (GitHub then retargets the siblings), or every
    /// sibling did.
    pub orphans: Vec<Orphan>,
    /// `needs_you.escalate_after_hours`.
    pub escalate_after: time::Duration,
}

/// An open ordering task whose sibling set is gone: the parent PR, or every sibling, merged
/// or closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Orphan {
    pub task: Uuid,
    /// The parent PR the ordering mark is on.
    pub parent: i64,
    pub prs: Vec<i64>,
    /// The order was carried out: the thread names a lower PR and every other sibling
    /// targets its branch. The task is then completed, else cancelled.
    pub done: bool,
    /// Why the set is gone, in words.
    pub why: String,
}

/// No sibling sets.
pub fn none() -> &'static StackOrderContext {
    static EMPTY: std::sync::OnceLock<StackOrderContext> = std::sync::OnceLock::new();
    EMPTY.get_or_init(StackOrderContext::default)
}

/// Two or more open PRs on one parent PR's branch, as the rule pass found them: on the PR's
/// own target branch, or recorded by an ordering mark on its parent (or grandparent, once
/// the PR moved onto the chosen lower PR) that names it.
#[derive(Debug, Clone, PartialEq)]
pub struct SiblingSet {
    /// The parent PR's stored snapshot: the set targets its source branch.
    pub parent: PrSnapshot,
    /// The task linked to the parent PR, if any.
    pub parent_task: Option<Uuid>,
    /// The set's PRs, lowest number first.
    pub members: Vec<SetMember>,
    /// `(bottom, upper)` pairs proven by GitHub ancestry; used when GitHub cut commit lists
    /// and has not yet updated the upper PR's base ref.
    pub ancestry: Vec<(i64, i64)>,
    /// Who would be asked now.
    pub coordinator: Coordinator,
    /// The ordering task, once asked.
    pub ask: Option<OrderAsk>,
    /// The earlier ordering task of this same set, which the engine closed: the set formed
    /// again and is asked anew.
    pub previous: Option<Uuid>,
    /// GitHub shows the deciding PR's head contains the chosen lower PR's current head (a
    /// compare read, cached per pair of heads), checked only when its stored commit list was
    /// cut, so `pushed` cannot tell.
    pub rebased: bool,
}

impl SiblingSet {
    pub fn numbers(&self) -> Vec<i64> {
        self.members.iter().map(|m| m.number).collect()
    }

    pub fn member(&self, number: i64) -> Option<&SetMember> {
        self.members.iter().find(|m| m.number == number)
    }

    /// The parent PR's branch.
    pub fn branch(&self) -> &str {
        &self.parent.change.source_branch
    }
}

/// One PR of a sibling set.
#[derive(Debug, Clone, PartialEq)]
pub struct SetMember {
    pub number: i64,
    /// Its stored snapshot (`None`: not stored).
    pub snapshot: Option<PrSnapshot>,
    /// The task linked to it, if any.
    pub task: Option<Uuid>,
    /// The agent holding that task, if any.
    pub owner: Option<Uuid>,
    /// Its snapshot is open and older than the pass allows (the drain did not refresh it):
    /// its head may be out of date, so it proves no rebase.
    pub stale: bool,
}

/// Who orders a sibling set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coordinator {
    Agent(Uuid),
    Human,
}

impl Coordinator {
    pub fn agent(self) -> Option<Uuid> {
        match self {
            Self::Agent(a) => Some(a),
            Self::Human => None,
        }
    }

    /// As an action's detail shows it: the agent's id, or `"human"`.
    pub fn detail(self) -> String {
        match self {
            Self::Agent(a) => a.to_string(),
            Self::Human => "human".into(),
        }
    }
}

/// The ordering task of a set, from its mark and the task's own rows.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderAsk {
    pub task: Uuid,
    /// `None`: the task is gone.
    pub status: Option<TaskStatus>,
    /// When the question was asked (the mark's creation).
    pub asked_at: OffsetDateTime,
    /// The agent it was addressed to (`None`: the human).
    pub coordinator: Option<Uuid>,
    /// Whether it was escalated to the human already.
    pub escalated: bool,
    /// The engine began closing it (`closing` on the mark) and the `closed` flag is not
    /// written yet: once the task is finished, the close runs again to write it.
    pub closing: bool,
    /// The task's thread, oldest first.
    pub thread: Vec<ThreadPost>,
}

/// One message of the ordering task's thread.
#[derive(Debug, Clone, PartialEq)]
pub struct ThreadPost {
    /// Written by the engine itself (a system note): never an answer.
    pub engine: bool,
    pub body: String,
    pub at: OffsetDateTime,
}

/// The sibling `text` names as "#N at the bottom", when it names exactly one PR of `prs` so
/// (any case, any whitespace between the words). Numbers outside the set are ignored.
pub fn bottom_of(text: &str, prs: &[i64]) -> Option<i64> {
    let text = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let mut found: Option<i64> = None;
    for (i, _) in text.match_indices('#') {
        let after = &text[i + 1..];
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 || !after[digits..].starts_with(" at the bottom") {
            continue;
        }
        let Ok(n) = after[..digits].parse::<i64>() else {
            continue;
        };
        if !prs.contains(&n) {
            continue;
        }
        match found {
            Some(f) if f != n => return None,
            _ => found = Some(n),
        }
    }
    found
}

/// The decision in the ordering task's thread: the newest post that is not the engine's own
/// (except the engine's decision, [`DECIDED_NOTE`]) and names exactly one sibling as "#N at
/// the bottom".
pub fn answer(thread: &[ThreadPost], prs: &[i64]) -> Option<i64> {
    answer_post(thread, prs).map(|(n, _)| n)
}

/// `answer` with the time of the post that gave it.
fn answer_post(thread: &[ThreadPost], prs: &[i64]) -> Option<(i64, OffsetDateTime)> {
    let mut posts: Vec<&ThreadPost> = thread
        .iter()
        .filter(|p| !p.engine || p.body.contains(DECIDED_NOTE))
        .collect();
    // The thread is in posting order; a stable sort by time keeps that order for ties.
    posts.sort_by_key(|p| p.at);
    posts
        .iter()
        .rev()
        .find_map(|p| bottom_of(&p.body, prs).map(|n| (n, p.at)))
}

/// The sibling another sibling already depends on: the bottom of an order being carried out
/// (a retarget happened, or its rebase reached GitHub before the base update). `None` while
/// every sibling still targets the parent's branch and no ancestry proves a move.
pub fn bottom_in_place(members: &[SetMember]) -> Option<i64> {
    bottom_in_place_with_ancestry(members, &[])
}

pub fn bottom_in_place_with_ancestry(
    members: &[SetMember],
    ancestry: &[(i64, i64)],
) -> Option<i64> {
    // A stale snapshot proves no relation ([`stale_order`] defers while one may hide one).
    let below = |b: &SetMember, m: &SetMember| !b.stale && !m.stale && related(b, m, ancestry);
    let lowers: Vec<&SetMember> = members
        .iter()
        .filter(|b| members.iter().any(|m| below(b, m)))
        .collect();
    // In a chain of three or more, the root: a lower that is not itself above another.
    lowers
        .iter()
        .find(|b| !members.iter().any(|m| below(m, b)))
        .or(lowers.first())
        .map(|b| b.number)
}

/// Whether `b` is, by its stored snapshots, directly or by ancestry below `m`.
fn related(b: &SetMember, m: &SetMember, ancestry: &[(i64, i64)]) -> bool {
    m.number != b.number
        && b.snapshot.as_ref().is_some_and(|bs| {
            m.snapshot.as_ref().is_some_and(|s| {
                s.change.target_branch == bs.change.source_branch
                    || pushed(s, bs)
                    || ancestry.contains(&(b.number, m.number))
            })
        })
}

/// Whether a stale snapshot shows two siblings related: the order in place is unknown
/// until it is read again, so an answer is not acted on (it could reverse a carried-out
/// order into a dependency loop).
pub fn stale_order(members: &[SetMember], ancestry: &[(i64, i64)]) -> Option<i64> {
    members.iter().find_map(|b| {
        members
            .iter()
            .find(|m| (b.stale || m.stale) && related(b, m, ancestry))
            .map(|m| if b.stale { b.number } else { m.number })
    })
}

/// The bottom in effect: the answer in the thread, except while an earlier order with
/// another bottom is partly carried out: that order stands (a changed bottom is refused,
/// [`LOCKED_NOTE`]), since reversing it in place would make the branches depend on each
/// other in a loop.
pub fn effective_lower(thread: &[ThreadPost], members: &[SetMember]) -> Option<i64> {
    effective_lower_with_ancestry(thread, members, &[])
}

pub fn effective_lower_with_ancestry(
    thread: &[ThreadPost],
    members: &[SetMember],
    ancestry: &[(i64, i64)],
) -> Option<i64> {
    let prs: Vec<i64> = members.iter().map(|m| m.number).collect();
    let chosen = answer(thread, &prs)?;
    Some(bottom_in_place_with_ancestry(members, ancestry).unwrap_or(chosen))
}

/// Green CI and no open review findings.
pub fn clean(s: &PrSnapshot) -> bool {
    s.checks.rollup == CheckRollup::Passing && findings_note::items(s).is_empty()
}

/// Whether the member is read and a draft.
fn is_draft(m: &SetMember) -> bool {
    m.snapshot.as_ref().is_some_and(|s| s.change.draft)
}

/// The siblings that can go at the bottom: those that are not drafts (a draft cannot merge
/// first), lowest number first.
pub fn choices(members: &[SetMember]) -> Vec<i64> {
    members
        .iter()
        .filter(|m| !is_draft(m))
        .map(|m| m.number)
        .collect()
}

/// The recommended lower PR among those that are not drafts: the lowest-numbered clean one,
/// else the lowest number.
pub fn recommend(members: &[SetMember]) -> i64 {
    let ready: Vec<&SetMember> = members.iter().filter(|m| !is_draft(m)).collect();
    ready
        .iter()
        .find(|m| m.snapshot.as_ref().is_some_and(clean))
        .or(ready.first())
        .map_or(0, |m| m.number)
}

/// The facts the ordering task's body holds.
pub fn facts(set: &SiblingSet, recommended: i64) -> String {
    let branch = set.branch().replace('`', "");
    let p = set.parent.change.number;
    let prs = set.numbers();
    let mut out = format!(
        "PRs {} all target `{branch}`, the branch of PR #{p}. A linear stack holds one PR per \
         branch, so one of them stays at the bottom (on `{branch}`) and the others are rebased \
         onto it.\n\n",
        hashes(&prs)
    );
    let mut seen: Vec<(&str, usize)> = Vec::new();
    for m in &set.members {
        let Some(s) = &m.snapshot else {
            out.push_str(&format!("- PR #{}: not read yet\n", m.number));
            continue;
        };
        let findings = findings_note::items(s).len();
        let files: Vec<&str> = s.change.files.iter().map(|f| f.path.as_str()).collect();
        for f in &files {
            match seen.iter_mut().find(|(p, _)| p == f) {
                Some((_, n)) => *n += 1,
                None => seen.push((f, 1)),
            }
        }
        let mut shown: Vec<String> = files
            .iter()
            .take(MAX_FILES)
            .map(|f| format!("`{}`", f.replace('`', "")))
            .collect();
        if files.len() > MAX_FILES {
            shown.push(format!("and {} more", files.len() - MAX_FILES));
        }
        let more = if s.change.files_complete { "" } else { "+" };
        out.push_str(&format!(
            "- PR #{} (`{}`): CI {}, {findings} open review finding{}; {}{more} changed \
             file{}{}{}\n",
            m.number,
            s.change.source_branch.replace('`', ""),
            s.checks.rollup.as_str(),
            if findings == 1 { "" } else { "s" },
            files.len(),
            if files.len() == 1 { "" } else { "s" },
            if shown.is_empty() { "" } else { ": " },
            shown.join(", "),
        ));
    }
    let overlap: Vec<String> = seen
        .iter()
        .filter(|(_, n)| *n > 1)
        .map(|(f, _)| format!("`{}`", f.replace('`', "")))
        .collect();
    if overlap.is_empty() {
        out.push_str("\nNo file is changed by more than one of them.\n");
    } else {
        out.push_str(&format!(
            "\nChanged by more than one of them: {}.\n",
            overlap.join(", ")
        ));
    }
    let drafts: Vec<i64> = set
        .members
        .iter()
        .filter(|m| is_draft(m))
        .map(|m| m.number)
        .collect();
    let ready = choices(&set.members);
    if !drafts.is_empty() {
        out.push_str(&format!(
            "\n{} {} a draft, which cannot merge first, so {} above the ready PR{}.\n",
            hashes(&drafts),
            if drafts.len() == 1 { "is" } else { "are" },
            if drafts.len() == 1 {
                "it goes"
            } else {
                "they go"
            },
            if ready.len() == 1 { "" } else { "s" },
        ));
    }
    if let [only] = ready.as_slice() {
        out.push_str(&format!(
            "\nDecided by Axle: #{only} at the bottom, the only PR that is not a draft. Axle \
             asks each other PR's owner to rebase it onto #{only} and retargets it there. To \
             change it, post \"#N at the bottom\" in this task's thread."
        ));
        return out;
    }
    let why = match set.member(recommended).and_then(|m| m.snapshot.as_ref()) {
        Some(s) if clean(s) => "green CI and no open review findings",
        _ => "no PR is clean, so the lowest number",
    };
    out.push_str(&format!(
        "\nRecommendation: #{recommended} at the bottom ({why}).\n\nAnswer with a quick reply, \
         or post \"#N at the bottom\" in this task's thread. Axle then asks each other PR's \
         owner to rebase it onto the bottom PR and retargets it there."
    ));
    out
}

/// Whether `upper`'s stored commits prove it was rebased onto `lower`: they hold `lower`'s
/// head. A shared older commit proves nothing (two siblings branched from one unmerged commit
/// both list it), so a push to `lower` after the rebase waits until `upper` is rebased again.
/// GitHub lists only the last commits (`commits_complete` false beyond them): the rule pass
/// then asks GitHub for the ancestry ([`SiblingSet::rebased`]).
pub fn pushed(upper: &PrSnapshot, lower: &PrSnapshot) -> bool {
    if upper.change.head_sha.is_empty()
        || lower.change.head_sha.is_empty()
        || upper
            .change
            .head_sha
            .eq_ignore_ascii_case(&lower.change.head_sha)
    {
        return false;
    }
    let has = |sha: &str| {
        !sha.is_empty()
            && upper
                .change
                .commits
                .iter()
                .any(|c| c.sha.eq_ignore_ascii_case(sha))
    };
    has(&lower.change.head_sha)
}

/// Whether the order is in place: every upper PR targets `lower`'s branch and, with one
/// upper, GitHub shows it in an open stack right above `lower`. The retarget alone
/// completes the round while another open PR outside the round also targets the parent's
/// branch (a sibling joined mid-round: that stack cannot be registered, `stack_register`
/// waits for the new set's order, and that round waits for this one), while any PR of the
/// chain is a draft (`stack_register` skips a chain holding one), and without a write
/// credential (the engine cannot register the stack itself; asking for that is
/// `stack_register`'s own job, outside this round).
fn placed(set: &SiblingSet, lower: &PrSnapshot, ctx: &RuleContext) -> bool {
    let l = lower.change.number;
    let uppers: Vec<&SetMember> = set.members.iter().filter(|m| m.number != l).collect();
    let on_lower = |m: &&SetMember| {
        m.snapshot
            .as_ref()
            .is_some_and(|s| s.change.target_branch == lower.change.source_branch)
    };
    if !uppers.iter().all(on_lower) {
        return false;
    }
    let joined = ctx.siblings.iter().any(|x| {
        x.change.state == CrState::Open
            && x.change.target_branch == set.branch()
            && set.member(x.change.number).is_none()
    });
    // `stack_register` does not stack a chain holding a draft: with a draft anywhere in the
    // chosen chain (an upper, or a bottom the owner chose with "#N at the bottom"), the
    // retarget alone completes the round, and the stack is registered once it is ready.
    let draft = lower.change.draft || uppers.iter().any(|m| is_draft(m));
    if joined || !ctx.can_write || draft {
        return true;
    }
    match uppers.as_slice() {
        [one] => one
            .snapshot
            .as_ref()
            .and_then(|s| s.stack.as_ref()?.membership.as_ref())
            .filter(|m| m.open)
            .is_some_and(|m| m.position >= 2 && m.members.get(m.position - 2) == Some(&l)),
        _ => true,
    }
}

pub fn rule(s: &PrSnapshot, ctx: &RuleContext, now: OffsetDateTime) -> Decision {
    let skip = |reason: String| Decision::skip(RuleId::STACK_ORDER, reason);
    if !ctx.register_stacks {
        return skip("delivery.register_stacks is off".into());
    }
    // A round the live chain no longer reaches (the parent or every sibling merged or
    // closed): closed from any pass that finds it, this PR's open or not (a draft too).
    if let Some(o) = ctx.stack_order.orphans.first() {
        let set_key = format!(
            "stack_order:{}/{}#{}:{}",
            s.repo.host,
            s.repo.path,
            o.parent,
            list(&o.prs)
        );
        let (word, verb) = if o.done {
            ("done", "complete")
        } else {
            ("cancel", "cancel")
        };
        return Decision::Act(Action {
            rule: RuleId::STACK_ORDER,
            idempotency_key: format!("{set_key}:{}:{word}", o.task),
            reason: format!("{}: {verb} the ordering task {}", o.why, o.task),
            kind: ActionKind::CloseStackOrder {
                order_task: o.task,
                parent: o.parent,
                prs: o.prs.clone(),
                done: o.done,
            },
        });
    }
    if let Some(reason) = open_skip(s, ctx) {
        return skip(reason);
    }
    let number = s.change.number;
    // A draft is never asked about, but once a round that holds it is open (the order was
    // asked or decided from a ready sibling's pass), its own pass carries out its part: it
    // goes on top.
    let in_round = ctx.stack_order.sets.iter().any(|x| {
        x.member(number).is_some()
            && x.ask.as_ref().is_some_and(|a| {
                a.status
                    .is_some_and(|st| !matches!(st, TaskStatus::Done | TaskStatus::Cancelled))
            })
    });
    if s.change.draft && !in_round {
        return skip("PR is a draft".into());
    }
    let mut first: Option<Decision> = None;
    for set in ctx
        .stack_order
        .sets
        .iter()
        .filter(|x| x.member(number).is_some())
    {
        let d = decide_set(s, set, ctx, now);
        if matches!(d, Decision::Act(_)) {
            return d;
        }
        first.get_or_insert(d);
    }
    first.unwrap_or_else(|| {
        skip(format!(
            "no other open PR shares `{}` with this PR",
            s.change.target_branch
        ))
    })
}

fn decide_set(
    s: &PrSnapshot,
    set: &SiblingSet,
    ctx: &RuleContext,
    now: OffsetDateTime,
) -> Decision {
    let skip = |reason: String| Decision::skip(RuleId::STACK_ORDER, reason);
    let act = |key: String, reason: String, kind: ActionKind| {
        Decision::Act(Action {
            rule: RuleId::STACK_ORDER,
            idempotency_key: key,
            reason,
            kind,
        })
    };
    let number = s.change.number;
    let p = set.parent.change.number;
    let prs = set.numbers();
    let branch = set.branch();
    let set_key = format!(
        "stack_order:{}/{}#{p}:{}",
        s.repo.host,
        s.repo.path,
        list(&prs)
    );
    let Some(ask) = &set.ask else {
        // Asked from a ready sibling's pass only.
        if s.change.draft {
            return skip("PR is a draft".into());
        }
        // Asked only while the set stands as found: every sibling open, on the parent's
        // branch, and read.
        if set.parent.change.state != CrState::Open {
            return skip(format!(
                "parent PR #{p} is {}",
                set.parent.change.state.as_str()
            ));
        }
        for m in &set.members {
            let Some(ms) = &m.snapshot else {
                return skip(format!("PR #{} is not read yet", m.number));
            };
            if ms.change.state != CrState::Open || ms.change.target_branch != branch {
                return skip(format!(
                    "PR #{} no longer targets `{branch}` as an open PR",
                    m.number
                ));
            }
        }
        // Drafts go on top: only a sibling that is not a draft can be the bottom. This pass
        // is a ready sibling's, so there is one at least; with exactly one, the engine picks
        // it without asking. Drafts are ordered among themselves by a later round, when
        // they share the bottom PR's branch.
        let ready = choices(&set.members);
        // Under the parent PR's task, else this PR's own.
        let Some(parent_task) = set.parent_task.or(ctx.task.as_ref().map(|t| t.task_id)) else {
            return skip(format!("parent PR #{p} is linked to no task"));
        };
        let recommended = recommend(&set.members);
        let decided = match ready.as_slice() {
            [only] if ready.len() < prs.len() => Some(*only),
            _ => None,
        };
        // The engine decides alone only on fresh reads: a stale snapshot may still show a
        // draft that has since been marked ready, which would make it a choice to ask about.
        if decided.is_some()
            && let Some(m) = set.members.iter().find(|m| m.stale)
        {
            return skip(format!(
                "PR #{}'s snapshot is out of date: waiting for a fresh read before deciding \
                 the order",
                m.number
            ));
        }
        let to = match set.coordinator {
            Coordinator::Agent(a) => format!("coordinator agent {a}"),
            Coordinator::Human => "the human".to_string(),
        };
        let ask_key = match set.previous {
            Some(prev) => format!("{set_key}:ask:after:{prev}"),
            None => format!("{set_key}:ask"),
        };
        let reason = match decided {
            Some(n) => format!(
                "siblings {} on `{branch}`: #{n} at the bottom (decided by Axle: the others are \
                 drafts)",
                hashes(&prs)
            ),
            None => format!(
                "siblings {} on `{branch}`: ask {to} which goes at the bottom",
                hashes(&prs)
            ),
        };
        return act(
            ask_key,
            reason,
            ActionKind::AskStackOrder {
                parent: p,
                prs: prs.clone(),
                branch: branch.to_string(),
                parent_task,
                coordinator: set.coordinator.agent(),
                recommended,
                choices: ready,
                decided,
                body: facts(set, recommended),
            },
        );
    };
    let close = |done: bool, reason: String| {
        act(
            format!(
                "{set_key}:{}:{}",
                ask.task,
                if done { "done" } else { "cancel" }
            ),
            reason,
            ActionKind::CloseStackOrder {
                order_task: ask.task,
                parent: p,
                prs: prs.clone(),
                done,
            },
        )
    };
    match ask.status {
        // Closed by the engine, its `closed` flag lost: the close runs again (same key, so
        // a failed attempt is retried) and writes it, so the set is asked anew if it forms
        // again.
        Some(st @ (TaskStatus::Done | TaskStatus::Cancelled)) if ask.closing => {
            return close(
                st == TaskStatus::Done,
                format!(
                    "the ordering task {} is {}: finish the engine's close",
                    ask.task,
                    st.as_str()
                ),
            );
        }
        Some(st @ (TaskStatus::Done | TaskStatus::Cancelled)) => {
            return Decision::satisfied(
                RuleId::STACK_ORDER,
                format!(
                    "the ordering task {} for siblings {} is {}",
                    ask.task,
                    hashes(&prs),
                    st.as_str()
                ),
            );
        }
        None => return skip(format!("the ordering task {} is gone", ask.task)),
        Some(_) => {}
    }
    // The set broke (the parent or a sibling merged or closed): the question is moot.
    if set.parent.change.state != CrState::Open {
        return close(
            false,
            format!(
                "parent PR #{p} is {}: cancel the ordering task {}",
                set.parent.change.state.as_str(),
                ask.task
            ),
        );
    }
    // A stale snapshot cancels nothing: the live PR may be open again, or back in the set.
    let stale = |n: i64| {
        skip(format!(
            "PR #{n}'s snapshot is out of date: waiting for a fresh read before cancelling the \
             ordering task {}",
            ask.task
        ))
    };
    for m in &set.members {
        let Some(ms) = &m.snapshot else {
            return skip(format!("PR #{} is not read yet", m.number));
        };
        if ms.change.state != CrState::Open {
            if m.stale {
                return stale(m.number);
            }
            return close(
                false,
                format!(
                    "sibling PR #{} is {}: cancel the ordering task {}",
                    m.number,
                    ms.change.state.as_str(),
                    ask.task
                ),
            );
        }
        // Moved by hand onto a branch outside the set (neither the parent's nor another
        // sibling's): the order no longer describes it.
        let target = ms.change.target_branch.as_str();
        let inside = target == branch
            || set.members.iter().any(|o| {
                o.number != m.number
                    && o.snapshot
                        .as_ref()
                        .is_some_and(|os| os.change.source_branch == target)
            });
        if !inside {
            if m.stale {
                return stale(m.number);
            }
            return close(
                false,
                format!(
                    "sibling PR #{} now targets `{target}`, outside the set: cancel the ordering \
                     task {}",
                    m.number, ask.task
                ),
            );
        }
    }
    let Some((chosen, chosen_at)) = answer_post(&ask.thread, &prs) else {
        if ask.coordinator.is_some()
            && !ask.escalated
            && now - ask.asked_at >= ctx.stack_order.escalate_after
        {
            return act(
                format!("{set_key}:{}:escalate", ask.task),
                format!(
                    "no answer in the ordering task {} since {}: ask the human",
                    ask.task, ask.asked_at
                ),
                ActionKind::EscalateStackOrder {
                    order_task: ask.task,
                    parent: p,
                    prs: prs.clone(),
                    // The ready siblings as they are now (a draft marked ready since the
                    // ask is offered too); every one a draft again: all of them.
                    choices: match choices(&set.members) {
                        c if c.is_empty() => prs.clone(),
                        c => c,
                    },
                },
            );
        }
        return skip(format!(
            "siblings {} on `{branch}`: waiting for the order (ordering task {})",
            hashes(&prs),
            ask.task
        ));
    };
    if let Some(n) = stale_order(&set.members, &set.ancestry) {
        return skip(format!(
            "PR #{n}'s snapshot is out of date: waiting for a fresh read before acting on the \
             order (ordering task {})",
            ask.task
        ));
    }
    // A newer answer naming another bottom while the earlier order is partly carried out:
    // refused (once, with how to undo the moves), and the earlier order goes on.
    let lower = match bottom_in_place_with_ancestry(&set.members, &set.ancestry) {
        Some(b) if b != chosen => {
            let noted = ask
                .thread
                .iter()
                .any(|t| t.engine && t.at >= chosen_at && t.body.starts_with(LOCKED_NOTE));
            if !noted {
                let low = set
                    .member(b)
                    .and_then(|m| m.snapshot.as_ref())
                    .expect("every member was read above");
                let lower_branch = low.change.source_branch.clone();
                let moved: Vec<i64> = set
                    .members
                    .iter()
                    .filter(|m| {
                        m.snapshot
                            .as_ref()
                            .is_some_and(|s| s.change.target_branch == lower_branch)
                    })
                    .map(|m| m.number)
                    .collect();
                return act(
                    format!(
                        "{set_key}:{}:locked:{chosen}@{}",
                        ask.task,
                        chosen_at.unix_timestamp_nanos()
                    ),
                    format!(
                        "the ordering task {} now names #{chosen} at the bottom, but {} already \
                         target `{lower_branch}` above PR #{b}: keep #{b}, tell the coordinator",
                        ask.task,
                        hashes(&moved)
                    ),
                    ActionKind::NoteStackOrderLocked {
                        order_task: ask.task,
                        chosen,
                        lower: b,
                        lower_branch,
                        parent_branch: branch.to_string(),
                        moved,
                        coordinator: ask.coordinator.or(set.coordinator.agent()),
                    },
                );
            }
            b
        }
        _ => chosen,
    };
    let low = set
        .member(lower)
        .and_then(|m| m.snapshot.as_ref())
        .expect("every member was read above");
    let lower_branch = low.change.source_branch.as_str();
    if placed(set, low, ctx) {
        return close(
            true,
            format!(
                "every PR of {} is on `{lower_branch}` above PR #{lower}: the ordering task {} \
                 is done",
                hashes(&prs),
                ask.task
            ),
        );
    }
    if number == lower {
        return skip(format!(
            "PR #{lower} is at the bottom: waiting for {} to move onto `{lower_branch}`",
            hashes(
                &prs.iter()
                    .copied()
                    .filter(|n| *n != lower)
                    .collect::<Vec<_>>()
            )
        ));
    }
    let me = set.member(number).expect("filtered on membership");
    if s.change.target_branch == lower_branch {
        return Decision::satisfied(
            RuleId::STACK_ORDER,
            format!(
                "PR #{number} targets `{lower_branch}` (PR #{lower}), as the ordering task {} \
                 decided; stack_register stacks it",
                ask.task
            ),
        );
    }
    if (pushed(s, low) || set.rebased) && set.member(lower).is_some_and(|m| m.stale) {
        return skip(format!(
            "PR #{lower}'s snapshot is out of date: waiting for a fresh read of its head before \
             retargeting PR #{number} onto `{lower_branch}`"
        ));
    }
    // The upper's task owner carries the order out (the coordinator, when it holds that
    // task); with no owner, the coordinator the question went to (an agent, or the human).
    let fallback = match me.owner {
        Some(_) => None,
        None => Some(
            ask.coordinator
                .or(set.coordinator.agent())
                .map_or(Coordinator::Human, Coordinator::Agent),
        ),
    };
    if pushed(s, low) || set.rebased {
        let why = format!(
            "PR #{number} is rebased onto PR #{lower} (the order the ordering task {} \
             decided): retarget it onto `{lower_branch}`",
            ask.task
        );
        let key = format!(
            "stack_order:{}:{}:retarget:{lower}->{lower_branch}",
            pr_label(s),
            ask.task
        );
        return if ctx.can_write {
            act(
                key,
                why,
                ActionKind::RetargetStackOrder {
                    lower,
                    base: lower_branch.to_string(),
                    order_task: ask.task,
                    fallback,
                },
            )
        } else {
            act(
                format!("{key}:note"),
                format!("{why}; no write credential: tell the owner the gh command"),
                ActionKind::NoteStackOrderRetarget {
                    lower,
                    base: lower_branch.to_string(),
                    order_task: ask.task,
                    fallback,
                },
            )
        };
    }
    // Keyed on the lower PR's head too: a push to it after the rebase asks again.
    act(
        format!(
            "stack_order:{}:{}:onto:{lower}@{}:wake",
            pr_label(s),
            ask.task,
            low.change.head_sha
        ),
        format!(
            "the ordering task {} put PR #{lower} at the bottom: ask PR #{number}'s owner to \
             rebase it onto `{lower_branch}`",
            ask.task
        ),
        ActionKind::WakeStackOrder {
            lower,
            lower_branch: lower_branch.to_string(),
            parent_branch: branch.to_string(),
            upper_branch: s.change.source_branch.clone(),
            order_task: ask.task,
            fallback,
        },
    )
}

impl crate::delivery::engine::registry::Rule for StackOrder {
    fn id(&self) -> &'static str {
        RuleId::STACK_ORDER.as_str()
    }

    fn label(&self) -> &'static str {
        "Stack order"
    }

    fn needs(&self) -> crate::delivery::engine::model::FieldSet {
        use crate::delivery::engine::model::SnapField::*;
        crate::delivery::engine::model::FieldSet::of(&[
            State, Draft, Head, Base, Commits, Files, Checks, Stack,
        ])
    }

    fn decide(
        &self,
        s: &PrSnapshot,
        _marks: &[EngineMark],
        ctx: &RuleContext,
        now: OffsetDateTime,
    ) -> Decision {
        rule(s, ctx, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::engine::decide::stack_register::tests::pr;
    use crate::delivery::engine::decide::tests::{NOW, ctx};
    use crate::delivery::engine::model::{CheckRollup, Commit};

    const ORDER: Uuid = Uuid::from_u128(0x0e);
    const PARENT_TASK: Uuid = Uuid::from_u128(0x0a);
    const COORD: Uuid = Uuid::from_u128(0xc0);
    const OWNER: Uuid = Uuid::from_u128(0x0b);

    /// Parent #5 on `feat/b`; siblings `prs` (each `feat/<n>`) target it, green CI.
    fn set(prs: &[i64], coordinator: Coordinator, ask: Option<OrderAsk>) -> SiblingSet {
        SiblingSet {
            parent: pr(5, "feat/b", "main", None),
            parent_task: Some(PARENT_TASK),
            members: prs
                .iter()
                .map(|n| {
                    let mut s = pr(*n, &format!("feat/{n}"), "feat/b", None);
                    s.checks.rollup = CheckRollup::Passing;
                    SetMember {
                        number: *n,
                        snapshot: Some(s),
                        task: Some(Uuid::from_u128(*n as u128)),
                        owner: Some(OWNER),
                        stale: false,
                    }
                })
                .collect(),
            ancestry: Vec::new(),
            coordinator,
            ask,
            previous: None,
            rebased: false,
        }
    }

    #[test]
    fn stale_base_still_detects_the_rebased_bottom_from_commit_ancestry() {
        let mut s = set(&[8, 9], Coordinator::Human, None);
        let upper = s.members.iter_mut().find(|m| m.number == 9).unwrap();
        let snap = upper.snapshot.as_mut().unwrap();
        // GitHub has the rebased commit ancestry, but has not updated baseRefName yet.
        snap.change.target_branch = "feat/b".into();
        snap.change.commits_complete = false;
        s.ancestry.push((8, 9));
        assert_eq!(
            bottom_in_place_with_ancestry(&s.members, &s.ancestry),
            Some(8)
        );
    }

    #[test]
    fn the_root_of_an_ancestry_chain_is_the_bottom() {
        // 7 is below 6, which is below 8: the lowest number is not the bottom.
        let mut s = set(&[6, 7, 8], Coordinator::Human, None);
        s.ancestry = vec![(6, 8), (7, 6), (7, 8)];
        assert_eq!(
            bottom_in_place_with_ancestry(&s.members, &s.ancestry),
            Some(7)
        );
    }

    #[test]
    fn a_stale_base_proves_no_bottom() {
        let mut s = set(&[6, 7], Coordinator::Human, None);
        // #7's stored snapshot still targets #6's branch, but it is out of date.
        let upper = s.members.iter_mut().find(|m| m.number == 7).unwrap();
        upper.snapshot.as_mut().unwrap().change.target_branch = "feat/6".into();
        assert_eq!(bottom_in_place(&s.members), Some(6));
        s.members.iter_mut().find(|m| m.number == 7).unwrap().stale = true;
        assert_eq!(bottom_in_place(&s.members), None);
        // ...and the order in place is unknown, so an answer waits for a fresh read.
        assert_eq!(stale_order(&s.members, &[]), Some(7));
    }

    #[test]
    fn a_stale_head_proves_no_ancestry() {
        let mut s = set(&[6, 7], Coordinator::Human, None);
        s.ancestry = vec![(6, 7)];
        s.members[0].stale = true;
        assert_eq!(bottom_in_place_with_ancestry(&s.members, &s.ancestry), None);
    }

    #[test]
    fn ancestry_selected_lower_overrides_the_newest_answer() {
        let s = set(&[6, 7], Coordinator::Human, None);
        let thread = vec![
            ThreadPost {
                engine: false,
                body: "#6 at the bottom".into(),
                at: NOW - time::Duration::minutes(2),
            },
            ThreadPost {
                engine: false,
                body: "#7 at the bottom".into(),
                at: NOW - time::Duration::minutes(1),
            },
        ];
        assert_eq!(
            effective_lower_with_ancestry(&thread, &s.members, &[(6, 7)]),
            Some(6)
        );
    }

    fn asked(coordinator: Option<Uuid>, posts: &[(bool, &str)]) -> OrderAsk {
        OrderAsk {
            task: ORDER,
            status: Some(TaskStatus::Open),
            asked_at: NOW - time::Duration::hours(1),
            coordinator,
            escalated: false,
            closing: false,
            thread: posts
                .iter()
                .enumerate()
                .map(|(i, (engine, body))| ThreadPost {
                    engine: *engine,
                    body: (*body).into(),
                    at: NOW - time::Duration::minutes(50 - i as i64),
                })
                .collect(),
        }
    }

    fn decide_with(s: &PrSnapshot, c: &StackOrderContext, can_write: bool) -> Decision {
        let rc = RuleContext {
            stack_order: c,
            can_write,
            ..ctx(TaskStatus::Claimed)
        };
        rule(s, &rc, NOW)
    }

    fn with(set: SiblingSet) -> StackOrderContext {
        StackOrderContext {
            sets: vec![set],
            orphans: Vec::new(),
            escalate_after: time::Duration::hours(6),
        }
    }

    fn member(c: &StackOrderContext, n: i64) -> PrSnapshot {
        c.sets[0].member(n).unwrap().snapshot.clone().unwrap()
    }

    fn acted(d: Decision) -> Action {
        match d {
            Decision::Act(a) => a,
            d => panic!("expected an action, got {d:?}"),
        }
    }

    #[test]
    fn marks_titles_and_options() {
        let rule = mark_rule("acme/web", 5, &[9, 8]);
        assert_eq!(rule, "stack_order:acme/web:5:8,9");
        assert_eq!(parse_mark_rule(&rule), Some(("acme/web", 5, vec![8, 9])));
        assert_eq!(parse_mark_rule("stack_order:acme/web:5:8"), None);
        assert_eq!(title(&[8, 9], "feat/b"), "Order stack: #8 and #9 on feat/b");
        assert_eq!(
            title(&[2, 3, 4], "feat/b"),
            "Order stack: #2, #3 and #4 on feat/b"
        );
        assert_eq!(options(&[8, 9]), ["#8 at the bottom", "#9 at the bottom"]);
        assert_eq!(options(&[1, 2, 3, 4, 5]).len(), MAX_OPTIONS);
    }

    #[test]
    fn asks_the_agent_coordinator_once_per_set() {
        let c = with(set(&[8, 9], Coordinator::Agent(COORD), None));
        let a = acted(decide_with(&member(&c, 8), &c, true));
        let ActionKind::AskStackOrder {
            parent,
            prs,
            branch,
            parent_task,
            coordinator,
            recommended,
            choices,
            decided,
            body,
        } = &a.kind
        else {
            panic!("{a:?}");
        };
        assert_eq!((choices.as_slice(), *decided), (&[8, 9][..], None));
        assert_eq!(
            (*parent, prs.as_slice(), branch.as_str()),
            (5, &[8, 9][..], "feat/b")
        );
        assert_eq!(
            (*parent_task, *coordinator, *recommended),
            (PARENT_TASK, Some(COORD), 8)
        );
        assert!(body.contains("Recommendation: #8 at the bottom"), "{body}");
        assert!(a.kind.needs_open_pr() && !a.kind.forge_write());
        // The same key from the other sibling's pass: one ask per set.
        let b = acted(decide_with(&member(&c, 9), &c, true));
        assert_eq!(
            a.idempotency_key,
            "stack_order:github.com/acme/web#5:8,9:ask"
        );
        assert_eq!(a.idempotency_key, b.idempotency_key);
    }

    #[test]
    fn asks_the_human_without_an_agent_and_recommends_the_clean_one() {
        let mut s = set(&[8, 9], Coordinator::Human, None);
        s.members[0].snapshot.as_mut().unwrap().checks.rollup = CheckRollup::Failing;
        let c = with(s);
        let a = acted(decide_with(&member(&c, 9), &c, true));
        match a.kind {
            ActionKind::AskStackOrder {
                coordinator,
                recommended,
                ..
            } => assert_eq!((coordinator, recommended), (None, 9)),
            k => panic!("{k:?}"),
        }
        assert!(a.reason.contains("the human"), "{}", a.reason);
    }

    #[test]
    fn answers_ignore_the_engine_and_numbers_outside_the_set() {
        let prs = [8, 9];
        assert_eq!(bottom_of("#9 at the bottom", &prs), Some(9));
        assert_eq!(bottom_of("Put #8   AT the\nbottom please", &prs), Some(8));
        assert_eq!(bottom_of("#7 at the bottom", &prs), None);
        assert_eq!(
            bottom_of("#8 at the bottom or #9 at the bottom", &prs),
            None
        );
        assert_eq!(bottom_of("#8 at the top", &prs), None);
        let thread = [
            ThreadPost {
                engine: false,
                body: "#8 at the bottom".into(),
                at: NOW - time::Duration::minutes(5),
            },
            ThreadPost {
                engine: true,
                body: "#9 at the bottom".into(),
                at: NOW - time::Duration::minutes(4),
            },
            ThreadPost {
                engine: false,
                body: "#7 at the bottom".into(),
                at: NOW - time::Duration::minutes(3),
            },
        ];
        assert_eq!(answer(&thread, &prs), Some(8));
        // A newer answer replaces an older one.
        let mut later = thread.to_vec();
        later.push(ThreadPost {
            engine: false,
            body: "actually #9 at the bottom".into(),
            at: NOW - time::Duration::minutes(1),
        });
        assert_eq!(answer(&later, &prs), Some(9));
    }

    #[test]
    fn waits_then_escalates_once() {
        let ask = asked(
            Some(COORD),
            &[(true, "#8 at the bottom / #9 at the bottom")],
        );
        let c = with(set(&[8, 9], Coordinator::Agent(COORD), Some(ask.clone())));
        let d = decide_with(&member(&c, 8), &c, true);
        assert!(matches!(d, Decision::Skip { .. }), "{d:?}");
        assert!(d.reason().contains("waiting for the order"), "{d:?}");
        let mut late = ask.clone();
        late.asked_at = NOW - time::Duration::hours(7);
        let c = with(set(&[8, 9], Coordinator::Agent(COORD), Some(late.clone())));
        let a = acted(decide_with(&member(&c, 8), &c, true));
        assert_eq!(
            a.kind,
            ActionKind::EscalateStackOrder {
                order_task: ORDER,
                parent: 5,
                prs: vec![8, 9],
                choices: vec![8, 9],
            }
        );
        assert_eq!(
            a.idempotency_key,
            format!("stack_order:github.com/acme/web#5:8,9:{ORDER}:escalate")
        );
        // Once: escalated already.
        late.escalated = true;
        let c = with(set(&[8, 9], Coordinator::Agent(COORD), Some(late.clone())));
        assert!(matches!(
            decide_with(&member(&c, 8), &c, true),
            Decision::Skip { .. }
        ));
        // Asked of the human: nobody to escalate to.
        late.escalated = false;
        late.coordinator = None;
        let c = with(set(&[8, 9], Coordinator::Human, Some(late)));
        assert!(matches!(
            decide_with(&member(&c, 8), &c, true),
            Decision::Skip { .. }
        ));
    }

    #[test]
    fn wakes_the_uppers_owner_then_retargets_after_the_push() {
        let ask = asked(Some(COORD), &[(false, "#8 at the bottom")]);
        let c = with(set(&[8, 9], Coordinator::Agent(COORD), Some(ask.clone())));
        // The lower PR waits.
        let d = decide_with(&member(&c, 8), &c, true);
        assert!(d.reason().starts_with("PR #8 is at the bottom"), "{d:?}");
        // The upper PR's owner is woken (it has one: no extra agent).
        let a = acted(decide_with(&member(&c, 9), &c, true));
        assert_eq!(
            a.kind,
            ActionKind::WakeStackOrder {
                lower: 8,
                lower_branch: "feat/8".into(),
                parent_branch: "feat/b".into(),
                upper_branch: "feat/9".into(),
                order_task: ORDER,
                fallback: None,
            }
        );
        assert!(a.kind.needs_open_pr() && !a.kind.forge_write());
        // No owner on the upper's task: the coordinator is woken too.
        let mut s = set(&[8, 9], Coordinator::Agent(COORD), Some(ask.clone()));
        s.members[1].owner = None;
        let c2 = with(s);
        match acted(decide_with(&member(&c2, 9), &c2, true)).kind {
            ActionKind::WakeStackOrder { fallback, .. } => {
                assert_eq!(fallback, Some(Coordinator::Agent(COORD)));
            }
            k => panic!("{k:?}"),
        }
        // Pushed: the upper's commits hold the lower's head. Retarget (with a credential).
        let mut upper = member(&c, 9);
        upper.change.commits.push(Commit {
            sha: member(&c, 8).change.head_sha,
            message: String::new(),
            authors: vec![],
        });
        let a = acted(decide_with(&upper, &c, true));
        assert_eq!(
            a.kind,
            ActionKind::RetargetStackOrder {
                lower: 8,
                base: "feat/8".into(),
                order_task: ORDER,
                fallback: None,
            }
        );
        assert!(a.kind.forge_write());
        assert_eq!(
            a.idempotency_key,
            format!("stack_order:github.com/acme/web#9:{ORDER}:retarget:8->feat/8")
        );
        // Without a write credential: the command note, under its own key.
        let n = acted(decide_with(&upper, &c, false));
        assert_eq!(
            n.kind,
            ActionKind::NoteStackOrderRetarget {
                lower: 8,
                base: "feat/8".into(),
                order_task: ORDER,
                fallback: None,
            }
        );
        assert_eq!(n.idempotency_key, format!("{}:note", a.idempotency_key));
        assert!(!n.kind.forge_write());
        // No owner on the upper's task: the command goes to the coordinator, the agent or
        // the human the question went to.
        for (coordinator, asked_to) in [
            (Coordinator::Agent(COORD), Some(COORD)),
            (Coordinator::Human, None),
        ] {
            let mut s = set(
                &[8, 9],
                coordinator,
                Some(asked(asked_to, &[(false, "#8 at the bottom")])),
            );
            s.members[1].owner = None;
            let c3 = with(s);
            match acted(decide_with(&upper, &c3, false)).kind {
                ActionKind::NoteStackOrderRetarget { fallback, .. } => {
                    assert_eq!(fallback, Some(coordinator));
                }
                k => panic!("{k:?}"),
            }
            match acted(decide_with(&member(&c3, 9), &c3, false)).kind {
                ActionKind::WakeStackOrder { fallback, .. } => {
                    assert_eq!(fallback, Some(coordinator));
                }
                k => panic!("{k:?}"),
            }
        }
    }

    #[test]
    fn completes_once_the_upper_is_stacked_above_the_lower() {
        let ask = asked(Some(COORD), &[(false, "#8 at the bottom")]);
        let mut s = set(&[8, 9], Coordinator::Agent(COORD), Some(ask.clone()));
        // Retargeted, not stacked yet: satisfied for the upper, nothing to close.
        s.members[1] = SetMember {
            snapshot: Some(pr(9, "feat/9", "feat/8", None)),
            ..s.members[1].clone()
        };
        let c = with(s.clone());
        let d = decide_with(&member(&c, 9), &c, true);
        assert!(matches!(d, Decision::Satisfied { .. }), "{d:?}");
        // Stacked right above #8: close as done.
        s.members[1].snapshot = Some(pr(9, "feat/9", "feat/8", Some((40, &[8, 9]))));
        let c = with(s);
        let a = acted(decide_with(&member(&c, 8), &c, true));
        assert_eq!(
            a.kind,
            ActionKind::CloseStackOrder {
                order_task: ORDER,
                parent: 5,
                prs: vec![8, 9],
                done: true
            }
        );
        // A closed ordering task is satisfied.
        let mut done = ask;
        done.status = Some(TaskStatus::Done);
        let c = with(set(&[8, 9], Coordinator::Agent(COORD), Some(done)));
        assert!(matches!(
            decide_with(&member(&c, 8), &c, true),
            Decision::Satisfied { .. }
        ));
    }

    #[test]
    fn a_broken_set_cancels_the_ordering_task() {
        let ask = asked(None, &[]);
        let mut s = set(&[8, 9], Coordinator::Human, Some(ask));
        s.members[1].snapshot.as_mut().unwrap().change.state = CrState::Closed;
        let c = with(s);
        match acted(decide_with(&member(&c, 8), &c, true)).kind {
            ActionKind::CloseStackOrder { done, .. } => assert!(!done),
            k => panic!("{k:?}"),
        }
    }

    #[test]
    fn three_siblings_retarget_both_uppers_and_close_when_both_moved() {
        let ask = asked(None, &[(false, "#2 at the bottom")]);
        let mut s = set(&[2, 3, 4], Coordinator::Human, Some(ask));
        let a = acted(decide_with(
            &member(&with(s.clone()), 3),
            &with(s.clone()),
            true,
        ));
        assert!(matches!(
            a.kind,
            ActionKind::WakeStackOrder { lower: 2, .. }
        ));
        let a = acted(decide_with(
            &member(&with(s.clone()), 4),
            &with(s.clone()),
            true,
        ));
        assert!(matches!(
            a.kind,
            ActionKind::WakeStackOrder { lower: 2, .. }
        ));
        // Both moved onto #2's branch (a new set there): this round is done.
        for i in [1, 2] {
            let n = s.members[i].number;
            s.members[i].snapshot = Some(pr(n, &format!("feat/{n}"), "feat/2", None));
        }
        let c = with(s);
        assert!(matches!(
            acted(decide_with(&member(&c, 2), &c, true)).kind,
            ActionKind::CloseStackOrder { done: true, .. }
        ));
    }

    #[test]
    fn off_drafts_and_lone_prs_skip() {
        let c = with(set(&[8, 9], Coordinator::Human, None));
        let rc = RuleContext {
            stack_order: &c,
            register_stacks: false,
            ..ctx(TaskStatus::Claimed)
        };
        assert_eq!(
            rule(&member(&c, 8), &rc, NOW).reason(),
            "delivery.register_stacks is off"
        );
        let mut draft = member(&c, 8);
        draft.change.draft = true;
        assert_eq!(decide_with(&draft, &c, true).reason(), "PR is a draft");
        let lone = pr(7, "feat/7", "feat/b", None);
        assert!(matches!(
            decide_with(&lone, &c, true),
            Decision::Skip { .. }
        ));
    }

    /// `set`, with the members `drafts` marked drafts.
    fn with_drafts(prs: &[i64], drafts: &[i64], ask: Option<OrderAsk>) -> StackOrderContext {
        let mut s = set(prs, Coordinator::Agent(COORD), ask);
        for m in &mut s.members {
            if drafts.contains(&m.number) {
                m.snapshot.as_mut().unwrap().change.draft = true;
            }
        }
        with(s)
    }

    #[test]
    fn one_ready_sibling_and_a_draft_is_decided_without_a_question() {
        // #8 is a draft, #9 is ready: #9 goes at the bottom, nothing is asked.
        let c = with_drafts(&[8, 9], &[8], None);
        // The draft's own pass does not ask.
        assert_eq!(
            decide_with(&member(&c, 8), &c, true).reason(),
            "PR is a draft"
        );
        let a = acted(decide_with(&member(&c, 9), &c, true));
        let ActionKind::AskStackOrder {
            prs,
            choices,
            decided,
            recommended,
            body,
            ..
        } = &a.kind
        else {
            panic!("{a:?}");
        };
        assert_eq!(prs.as_slice(), &[8, 9]);
        assert_eq!(
            (choices.as_slice(), *decided, *recommended),
            (&[9][..], Some(9), 9)
        );
        assert!(body.contains("Decided by Axle: #9 at the bottom"), "{body}");
        assert!(body.contains("#8 is a draft"), "{body}");
        assert!(
            a.reason
                .contains("#9 at the bottom (decided by Axle: the others are drafts)"),
            "{}",
            a.reason
        );
        assert_eq!(
            a.idempotency_key,
            "stack_order:github.com/acme/web#5:8,9:ask"
        );

        // Once created, the engine's posted decision is the answer: the draft is the upper
        // PR, so its own pass (no longer skipped) asks its owner to rebase it onto #9.
        let decided = asked(Some(COORD), &[(true, &decided_answer(9))]);
        assert_eq!(answer(&decided.thread, &[8, 9]), Some(9));
        let c = with_drafts(&[8, 9], &[8], Some(decided));
        let wake = acted(decide_with(&member(&c, 8), &c, true));
        match wake.kind {
            ActionKind::WakeStackOrder {
                lower,
                ref lower_branch,
                ..
            } => assert_eq!((lower, lower_branch.as_str()), (9, "feat/9")),
            k => panic!("{k:?}"),
        }
        // No escalation: the round is answered.
        let mut late = with_drafts(
            &[8, 9],
            &[8],
            Some(asked(Some(COORD), &[(true, &decided_answer(9))])),
        );
        late.sets[0].ask.as_mut().unwrap().asked_at = NOW - time::Duration::hours(30);
        assert!(!matches!(
            decide_with(&member(&late, 9), &late, true),
            Decision::Act(Action {
                kind: ActionKind::EscalateStackOrder { .. },
                ..
            })
        ));
        // The bottom's own pass waits for the draft to move.
        assert!(
            decide_with(&member(&c, 9), &c, true)
                .reason()
                .contains("PR #9 is at the bottom"),
        );

        // The draft retargeted onto #9: the round is done although stack_register does not
        // stack a draft.
        let mut s = set(
            &[8, 9],
            Coordinator::Agent(COORD),
            Some(asked(Some(COORD), &[(true, &decided_answer(9))])),
        );
        let d = s.members[0].snapshot.as_mut().unwrap();
        d.change.draft = true;
        d.change.target_branch = "feat/9".into();
        let c = with(s);
        assert!(matches!(
            acted(decide_with(&member(&c, 9), &c, true)).kind,
            ActionKind::CloseStackOrder { done: true, .. }
        ));
    }

    #[test]
    fn a_stale_sibling_snapshot_defers_the_engine_decision() {
        // #8 reads as a draft, but its snapshot is stale: it may be ready by now.
        let mut c = with_drafts(&[8, 9], &[8], None);
        c.sets[0].members[0].stale = true;
        assert!(
            decide_with(&member(&c, 9), &c, true)
                .reason()
                .contains("PR #8's snapshot is out of date"),
        );
    }

    #[test]
    fn a_human_answer_replaces_the_engine_decision() {
        let thread = asked(
            Some(COORD),
            &[(true, &decided_answer(9)), (false, "#8 at the bottom")],
        );
        assert_eq!(answer(&thread.thread, &[8, 9]), Some(8));
        // Other engine posts never answer.
        let other = asked(Some(COORD), &[(true, "#9 at the bottom")]);
        assert_eq!(answer(&other.thread, &[8, 9]), None);
    }

    #[test]
    fn a_draft_chosen_as_the_bottom_completes_once_the_ready_sibling_is_retargeted() {
        // #8 is a draft; the owner overrides the engine's decision with "#8 at the bottom".
        let ask = || {
            asked(
                Some(COORD),
                &[(true, &decided_answer(9)), (false, "#8 at the bottom")],
            )
        };
        assert_eq!(answer(&ask().thread, &[8, 9]), Some(8));
        // The ready #9 retargeted onto the draft's branch: stack_register skips a chain
        // holding a draft, so the retarget alone completes the round (with a write
        // credential too).
        let mut s = set(&[8, 9], Coordinator::Agent(COORD), Some(ask()));
        s.members[0].snapshot.as_mut().unwrap().change.draft = true;
        s.members[1].snapshot.as_mut().unwrap().change.target_branch = "feat/8".into();
        let c = with(s);
        for n in [8, 9] {
            assert!(
                matches!(
                    acted(decide_with(&member(&c, n), &c, true)).kind,
                    ActionKind::CloseStackOrder { done: true, .. }
                ),
                "PR #{n}"
            );
        }
    }

    #[test]
    fn two_ready_siblings_and_a_draft_ask_about_the_two() {
        let c = with_drafts(&[7, 8, 9], &[7], None);
        let a = acted(decide_with(&member(&c, 8), &c, true));
        let ActionKind::AskStackOrder {
            prs,
            choices,
            decided,
            recommended,
            body,
            ..
        } = &a.kind
        else {
            panic!("{a:?}");
        };
        assert_eq!(prs.as_slice(), &[7, 8, 9]);
        assert_eq!(
            (choices.as_slice(), *decided, *recommended),
            (&[8, 9][..], None, 8)
        );
        assert_eq!(options(choices), ["#8 at the bottom", "#9 at the bottom"]);
        assert!(body.contains("#7 is a draft"), "{body}");
        assert!(body.contains("Recommendation: #8 at the bottom"), "{body}");
        assert!(a.reason.contains("ask coordinator agent"), "{}", a.reason);
        // Unanswered past the stall: the human is offered the same two, not the draft.
        let mut late = asked(Some(COORD), &[]);
        late.asked_at = NOW - time::Duration::hours(7);
        let c = with_drafts(&[7, 8, 9], &[7], Some(late));
        match acted(decide_with(&member(&c, 8), &c, true)).kind {
            ActionKind::EscalateStackOrder { prs, choices, .. } => {
                assert_eq!((prs, choices), (vec![7, 8, 9], vec![8, 9]));
            }
            k => panic!("{k:?}"),
        }
        // A draft that becomes ready mid-round stays an upper PR of the order in effect.
        let ask = asked(Some(COORD), &[(false, "#9 at the bottom")]);
        let c = with_drafts(&[7, 8, 9], &[], Some(ask));
        match acted(decide_with(&member(&c, 7), &c, true)).kind {
            ActionKind::WakeStackOrder { lower, .. } => assert_eq!(lower, 9),
            k => panic!("{k:?}"),
        }
    }

    #[test]
    fn every_sibling_a_draft_skips() {
        let c = with_drafts(&[8, 9], &[8, 9], None);
        for n in [8, 9] {
            assert_eq!(
                decide_with(&member(&c, n), &c, true).reason(),
                "PR is a draft"
            );
        }
    }

    fn commit(sha: &str) -> Commit {
        Commit {
            sha: sha.into(),
            message: String::new(),
            authors: vec![],
        }
    }

    #[test]
    fn a_shared_older_commit_is_no_proof_of_the_rebase() {
        let mut lower = pr(6, "feat/6", "feat/b", None);
        lower.change.head_sha = "l2".into();
        lower.change.commits = vec![commit("c0"), commit("l2")];
        let mut upper = pr(7, "feat/7", "feat/b", None);
        upper.change.commits = vec![commit("c0"), commit("u1")];
        assert!(!pushed(&upper, &lower));
        upper.change.commits = vec![commit("c0"), commit("l2"), commit("u2")];
        assert!(pushed(&upper, &lower));
    }

    #[test]
    fn siblings_at_the_same_head_contain_neither_way() {
        let mut lower = pr(6, "feat/6", "feat/b", None);
        let mut upper = pr(7, "feat/7", "feat/b", None);
        for p in [&mut lower, &mut upper] {
            p.change.head_sha = "same".into();
            p.change.commits = vec![commit("c0"), commit("same")];
        }
        assert!(!pushed(&upper, &lower));
        assert!(!pushed(&lower, &upper));
    }

    #[test]
    fn a_set_formed_again_asks_under_a_new_key() {
        let first = with(set(&[6, 7], Coordinator::Human, None));
        let mut again = set(&[6, 7], Coordinator::Human, None);
        again.previous = Some(ORDER);
        let again = with(again);
        let a = acted(decide_with(&member(&first, 6), &first, true));
        let b = acted(decide_with(&member(&again, 6), &again, true));
        assert_ne!(a.idempotency_key, b.idempotency_key);
        assert!(b.idempotency_key.ends_with(&format!(":ask:after:{ORDER}")));
    }

    #[test]
    fn a_push_to_the_lower_keys_a_new_rebase_request() {
        let ask = asked(Some(COORD), &[(false, "#8 at the bottom")]);
        let s = set(&[8, 9], Coordinator::Agent(COORD), Some(ask));
        let c = with(s.clone());
        let a = acted(decide_with(&member(&c, 9), &c, true));
        assert!(matches!(a.kind, ActionKind::WakeStackOrder { .. }), "{a:?}");
        let mut moved = s;
        moved.members[0].snapshot.as_mut().unwrap().change.head_sha = "head8b".into();
        let c2 = with(moved);
        let b = acted(decide_with(&member(&c2, 9), &c2, true));
        assert!(matches!(b.kind, ActionKind::WakeStackOrder { .. }), "{b:?}");
        assert_ne!(a.idempotency_key, b.idempotency_key);
        assert!(
            b.idempotency_key.contains("onto:8@head8b"),
            "{}",
            b.idempotency_key
        );
    }

    #[test]
    fn an_ancestry_proof_retargets_a_cut_commit_list() {
        let ask = asked(Some(COORD), &[(false, "#8 at the bottom")]);
        let mut s = set(&[8, 9], Coordinator::Agent(COORD), Some(ask));
        s.members[1]
            .snapshot
            .as_mut()
            .unwrap()
            .change
            .commits_complete = false;
        let c = with(s.clone());
        assert!(matches!(
            acted(decide_with(&member(&c, 9), &c, true)).kind,
            ActionKind::WakeStackOrder { .. }
        ));
        s.rebased = true;
        let c = with(s);
        assert_eq!(
            acted(decide_with(&member(&c, 9), &c, true)).kind,
            ActionKind::RetargetStackOrder {
                lower: 8,
                base: "feat/8".into(),
                order_task: ORDER,
                fallback: None,
            }
        );
    }

    #[test]
    fn an_orphan_closes_from_a_closed_pr_too() {
        let mut closed = pr(5, "feat/b", "main", None);
        closed.change.state = CrState::Merged;
        let c = StackOrderContext {
            sets: Vec::new(),
            orphans: vec![Orphan {
                task: ORDER,
                parent: 5,
                prs: vec![8, 9],
                done: true,
                why: "parent PR #5 is merged".into(),
            }],
            escalate_after: time::Duration::hours(6),
        };
        let rc = RuleContext {
            stack_order: &c,
            ..ctx(TaskStatus::Claimed)
        };
        let a = acted(rule(&closed, &rc, NOW));
        assert_eq!(
            a.kind,
            ActionKind::CloseStackOrder {
                order_task: ORDER,
                parent: 5,
                prs: vec![8, 9],
                done: true
            }
        );
        assert_eq!(
            a.idempotency_key,
            format!("stack_order:github.com/acme/web#5:8,9:{ORDER}:done")
        );
        assert!(
            a.reason.starts_with("parent PR #5 is merged"),
            "{}",
            a.reason
        );
        // A task change, not about an open PR: `decide` keeps it on a merged PR.
        assert!(!a.kind.needs_open_pr());
    }

    #[test]
    fn a_changed_bottom_after_a_retarget_is_refused_once() {
        let mut ask = asked(
            Some(COORD),
            &[(false, "#8 at the bottom"), (false, "#9 at the bottom")],
        );
        let mut s = set(&[8, 9], Coordinator::Agent(COORD), Some(ask.clone()));
        // Nothing moved yet: the newer answer stands.
        let c = with(s.clone());
        assert!(matches!(
            acted(decide_with(&member(&c, 8), &c, true)).kind,
            ActionKind::WakeStackOrder { lower: 9, .. }
        ));
        // #9 already targets #8's branch: #8 stays, the coordinator is told.
        s.members[1].snapshot = Some(pr(9, "feat/9", "feat/8", None));
        let c = with(s.clone());
        let a = acted(decide_with(&member(&c, 8), &c, true));
        assert_eq!(
            a.kind,
            ActionKind::NoteStackOrderLocked {
                order_task: ORDER,
                chosen: 9,
                lower: 8,
                lower_branch: "feat/8".into(),
                parent_branch: "feat/b".into(),
                moved: vec![9],
                coordinator: Some(COORD),
            }
        );
        assert!(!a.kind.forge_write());
        // Noted: the earlier order goes on (#8 at the bottom waits for #9's stack).
        ask.thread.push(ThreadPost {
            engine: true,
            body: format!("{LOCKED_NOTE}: ..."),
            at: NOW,
        });
        s.ask = Some(ask);
        let c = with(s);
        let d = decide_with(&member(&c, 8), &c, true);
        assert!(d.reason().starts_with("PR #8 is at the bottom"), "{d:?}");
        let d = decide_with(&member(&c, 9), &c, true);
        assert!(matches!(d, Decision::Satisfied { .. }), "{d:?}");
    }

    #[test]
    fn a_stale_sibling_snapshot_cancels_nothing() {
        let ask = asked(Some(COORD), &[]);
        let mut s = set(&[8, 9], Coordinator::Agent(COORD), Some(ask));
        let closed = |s: &SiblingSet| {
            let c = with(s.clone());
            decide_with(&member(&c, 8), &c, true)
        };
        // Closed, or moved outside the set: a fresh snapshot cancels the ordering task, a
        // stale one waits for a fresh read.
        s.members[1].snapshot.as_mut().unwrap().change.state = CrState::Closed;
        assert!(matches!(
            acted(closed(&s)).kind,
            ActionKind::CloseStackOrder { done: false, .. }
        ));
        s.members[1].stale = true;
        let d = closed(&s);
        assert!(
            d.reason().contains("PR #9's snapshot is out of date"),
            "{d:?}"
        );
        s.members[1].snapshot.as_mut().unwrap().change.state = CrState::Open;
        s.members[1].snapshot.as_mut().unwrap().change.target_branch = "elsewhere".into();
        let d = closed(&s);
        assert!(matches!(d, Decision::Skip { .. }), "{d:?}");
        assert!(
            d.reason().contains("PR #9's snapshot is out of date"),
            "{d:?}"
        );
        s.members[1].stale = false;
        assert!(matches!(
            acted(closed(&s)).kind,
            ActionKind::CloseStackOrder { done: false, .. }
        ));
    }

    #[test]
    fn a_changed_bottom_waits_while_the_moved_sibling_is_stale() {
        let ask = asked(
            Some(COORD),
            &[(false, "#8 at the bottom"), (false, "#9 at the bottom")],
        );
        let mut s = set(&[8, 9], Coordinator::Agent(COORD), Some(ask));
        // #9 was retargeted onto #8, but its snapshot is out of date: the order in place
        // is unknown, so the newer answer is neither carried out nor refused yet.
        s.members[1].snapshot = Some(pr(9, "feat/9", "feat/8", None));
        s.members[1].stale = true;
        let c = with(s);
        let d = decide_with(&member(&c, 8), &c, true);
        assert!(matches!(d, Decision::Skip { .. }), "{d:?}");
        assert!(
            d.reason().contains("PR #9's snapshot is out of date"),
            "{d:?}"
        );
    }

    #[test]
    fn a_stale_lower_snapshot_proves_no_rebase() {
        let ask = asked(Some(COORD), &[(false, "#8 at the bottom")]);
        let mut s = set(&[8, 9], Coordinator::Agent(COORD), Some(ask));
        s.members[0].stale = true;
        let c = with(s);
        let mut upper = member(&c, 9);
        upper.change.commits.push(Commit {
            sha: member(&c, 8).change.head_sha,
            message: String::new(),
            authors: vec![],
        });
        let d = decide_with(&upper, &c, true);
        assert!(matches!(d, Decision::Skip { .. }), "{d:?}");
        assert!(d.reason().contains("out of date"), "{d:?}");
    }

    #[test]
    fn a_sibling_moved_outside_the_set_cancels_the_round() {
        let ask = asked(Some(COORD), &[(false, "#8 at the bottom")]);
        let mut s = set(&[8, 9], Coordinator::Agent(COORD), Some(ask));
        s.members[1].snapshot = Some(pr(9, "feat/9", "feat/other", None));
        let c = with(s);
        let a = acted(decide_with(&member(&c, 8), &c, true));
        assert!(
            matches!(a.kind, ActionKind::CloseStackOrder { done: false, .. }),
            "{a:?}"
        );
        assert!(a.reason.contains("outside the set"), "{}", a.reason);
    }

    #[test]
    fn a_lost_closed_flag_runs_the_close_again() {
        let mut ask = asked(Some(COORD), &[]);
        ask.status = Some(TaskStatus::Cancelled);
        ask.closing = true;
        let c = with(set(&[8, 9], Coordinator::Agent(COORD), Some(ask.clone())));
        let a = acted(decide_with(&member(&c, 8), &c, true));
        assert_eq!(
            a.kind,
            ActionKind::CloseStackOrder {
                order_task: ORDER,
                parent: 5,
                prs: vec![8, 9],
                done: false
            }
        );
        assert_eq!(
            a.idempotency_key,
            format!("stack_order:github.com/acme/web#5:8,9:{ORDER}:cancel")
        );
        // Flagged: satisfied.
        ask.closing = false;
        let c = with(set(&[8, 9], Coordinator::Agent(COORD), Some(ask)));
        assert!(matches!(
            decide_with(&member(&c, 8), &c, true),
            Decision::Satisfied { .. }
        ));
    }
}
