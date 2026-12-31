//! The forge-neutral model of a change request (a GitHub PR, a GitLab MR) and everything the
//! engine reads about it. Names are neutral ("change request", "merge state", "checks"); an
//! adapter maps its forge's words onto these.

use std::collections::BTreeMap;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::store;

/// Defines a snake_case enum whose `as_str()` is the same word serde writes.
macro_rules! word_enum {
    ($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $variant:ident => $word:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name { $($(#[$vmeta])* $variant),+ }

        impl $name {
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $word),+ }
            }
        }
    };
}

word_enum!(
    /// Which kind of forge hosts a repository.
    ForgeKind { Github => "github" }
);

impl FromStr for ForgeKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "github" => Ok(Self::Github),
            other => Err(format!("unknown forge `{other}`")),
        }
    }
}

/// A repository on a forge: kind, host (`github.com` or a self-hosted host) and path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgeRepo {
    pub forge: ForgeKind,
    pub host: String,
    pub path: String,
}

impl ForgeRepo {
    /// The store key of change request `number` in this repository.
    pub fn key(&self, number: i64) -> store::PrKey {
        store::PrKey {
            forge: self.forge.as_str().to_string(),
            host: self.host.clone(),
            repo_path: self.path.clone(),
            number,
        }
    }
}

word_enum!(CrState { Open => "open", Merged => "merged", Closed => "closed" });

word_enum!(MergeState {
    Clean => "clean",
    Behind => "behind",
    Conflict => "conflict",
    Blocked => "blocked",
    Unstable => "unstable",
    Unknown => "unknown",
});

word_enum!(
    /// How a merged change landed. `Linear` is a squash or a rebase where the forge cannot
    /// tell which (GitHub reads only the merge commit's parent count).
    MergeMethod {
        MergeCommit => "merge_commit",
        Squash => "squash",
        Rebase => "rebase",
        Linear => "linear",
    }
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Person {
    pub login: String,
    pub bot: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    pub sha: String,
    /// The commit subject, used for deterministic PR label classification.
    #[serde(default)]
    pub message: String,
    pub authors: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFile {
    pub path: String,
    pub additions: i64,
    pub deletions: i64,
    pub change: String,
    /// The path a renamed file had before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChangeRequest {
    pub number: i64,
    pub state: CrState,
    pub draft: bool,
    pub title: String,
    /// The description, cut at `BODY_MAX` characters and followed by the revert-mark lines
    /// past the cut (`None`: not read, or an older snapshot). Read for its revert marks (`delivery::followups::revert_marks`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    pub author: Option<Person>,
    pub source_branch: String,
    /// Whether the head branch lives in another repository (a fork), as the forge says
    /// (`None`: not read, an older snapshot). `source_branch` is the branch name alone, so
    /// a fork's `main` is not this repository's `main`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cross_repository: Option<bool>,
    pub target_branch: String,
    pub default_branch: Option<String>,
    pub head_sha: String,
    pub base_sha: String,
    pub mergeable: Option<bool>,
    pub merge_state: MergeState,
    pub commits: Vec<Commit>,
    pub commits_complete: bool,
    pub files: Vec<ChangedFile>,
    pub files_complete: bool,
    /// `files` is the forge's own per-file list read for this head and target (a renamed
    /// file with its old path, cut at `MAX_PR_FILES`), not the query's first page. The next
    /// observation of the same head and target carries it instead of reading it again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub files_listed: bool,
    /// The changed hunks of the head, read from the forge's per-file patches with the file
    /// list (`delivery::hunks::from_patches`) and carried with it; `None` when not read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hunks: Option<crate::delivery::hunks::HunkSet>,
    /// New-side line ranges read from the merge commit patch; only present for merged PRs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_hunks: Option<Vec<crate::store::DeliveryMergeHunkRange>>,
    /// Base-side line ranges read from the same patch (`path` before the merge); present
    /// with `merge_hunks`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_base_hunks: Option<Vec<crate::store::DeliveryMergeHunkRange>>,
    pub patch_hash: Option<String>,
    /// When reading this head's patch last failed (a transient or per-PR error, not a patch
    /// unknown by nature such as a missing or truncated file list). Set only while
    /// `patch_hash` is `None`; a later pass reads the files again once it is old enough.
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub patch_failed_at: Option<OffsetDateTime>,
    pub merge_commit_sha: Option<String>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub merged_at: Option<OffsetDateTime>,
    pub merge_method: Option<MergeMethod>,
    /// When the change request was opened (`None` in a snapshot stored before it was read).
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub opened_at: Option<OffsetDateTime>,
    /// When it was last marked ready for review (`None` when it never was a draft, or the
    /// forge did not say).
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub ready_at: Option<OffsetDateTime>,
    /// When the forge last changed the change request (GitHub's `updatedAt`): the order a
    /// webhook patch is checked against (`None` in a snapshot stored before it was read).
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub updated_at: Option<OffsetDateTime>,
}

impl ChangeRequest {
    /// When the change request last became ready for review: the later of when it was
    /// opened and when it was marked ready; `None` when neither is known.
    pub fn ready_since(&self) -> Option<OffsetDateTime> {
        self.opened_at.max(self.ready_at)
    }
}

word_enum!(CheckRollup {
    Passing => "passing",
    Pending => "pending",
    Failing => "failing",
    None => "none",
});

word_enum!(CheckState {
    Pending => "pending",
    Passing => "passing",
    Failing => "failing",
    Neutral => "neutral",
    Skipped => "skipped",
});

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub name: String,
    pub source: Option<String>,
    pub state: CheckState,
    pub required: bool,
    pub url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checks {
    pub rollup: CheckRollup,
    pub items: Vec<Check>,
    pub complete: bool,
}

word_enum!(Verdict {
    Approved => "approved",
    ChangesRequested => "changes_requested",
    Commented => "commented",
    /// An approval or change request someone dismissed: it no longer stands.
    Dismissed => "dismissed",
});

word_enum!(
    /// The reviewer's standing in the repository.
    Access {
        Owner => "owner",
        Member => "member",
        Collaborator => "collaborator",
        Contributor => "contributor",
        None => "none",
        Unknown => "unknown",
    }
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    /// The forge's id for the review (GitHub's node id), which a review webhook names
    /// (`None` in a snapshot stored before it was read).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub reviewer: Person,
    pub access: Access,
    pub verdict: Verdict,
    pub head_sha: Option<String>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub submitted_at: Option<OffsetDateTime>,
    /// How many review comments the review holds (`None`: not read). A reviewer's round
    /// with none is clean.
    #[serde(default)]
    pub comments: Option<i64>,
}

/// The PR's reviews, oldest first: every review the forge returned (the last 100 on
/// GitHub), not only each reviewer's latest, so a reviewer's earlier rounds and verdicts
/// are there too. `standing` gives each reviewer's verdict that counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reviews {
    pub items: Vec<Review>,
    /// Every review the forge holds was read (`false`: older ones are missing). A snapshot
    /// stored before this was recorded reads as complete.
    #[serde(default = "complete_default")]
    pub complete: bool,
}

/// The login a review without an author is recorded under (GitHub's name for a deleted
/// account).
pub const GHOST_LOGIN: &str = "ghost";

fn complete_default() -> bool {
    true
}

impl Reviews {
    /// Each reviewer's standing verdict: their latest approval, change request or dismissal
    /// (a plain comment does not change it), as GitHub counts it. A dismissed review stands
    /// for nothing, so it is left out; a reviewer whose latest opinion was dismissed has no
    /// standing. A review without an author (`ghost`, a deleted account) cannot be told
    /// apart from another, so each one stands on its own: a later one never replaces an
    /// earlier change request. Ordered by submission (a review without a time sorts first).
    pub fn standing(&self) -> Vec<&Review> {
        let mut latest: Vec<&Review> = Vec::new();
        for r in self
            .items
            .iter()
            .filter(|r| r.verdict != Verdict::Commented)
        {
            let ghost = r.reviewer.login.eq_ignore_ascii_case(GHOST_LOGIN);
            match latest
                .iter_mut()
                .find(|l| !ghost && l.reviewer.login.eq_ignore_ascii_case(&r.reviewer.login))
            {
                // Items come oldest first: by time when both have one, else the later item
                // (the connection's order) wins.
                Some(l)
                    if r.submitted_at.is_none()
                        || l.submitted_at.is_none()
                        || r.submitted_at >= l.submitted_at =>
                {
                    *l = r
                }
                Some(_) => {}
                None => latest.push(r),
            }
        }
        latest.retain(|r| r.verdict != Verdict::Dismissed);
        latest.sort_by_key(|r| r.submitted_at);
        latest
    }
}

/// Characters kept of a change request's description.
pub const BODY_MAX: usize = 4_000;

/// Characters kept per comment body.
pub const COMMENT_BODY_MAX: usize = 4_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comment {
    pub id: String,
    pub author: Option<Person>,
    pub body: String,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    pub url: Option<String>,
    /// What a thread reply's full body said before it was cut at `COMMENT_BODY_MAX`
    /// (`github::map`). `None`: not read so (an older snapshot, or not a thread reply); the
    /// kept `body` is read instead (`review::reply_marks`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<ReplyMarks>,
}

/// The review marks of a thread reply, read from its whole body.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyMarks {
    /// Its verdict marker (`review::reply_verdict`), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
    /// It ends in Axle's terminal attribution (`review::axle_attributed`); who posted it is
    /// checked apart.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub axle: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thread {
    pub resolved: bool,
    pub outdated: bool,
    pub path: Option<String>,
    pub line: Option<i64>,
    /// The diff side `line` is on (`LEFT`: the base, `RIGHT`: the head); `None` when the
    /// forge did not say (an older snapshot).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side: Option<String>,
    pub first: Option<Comment>,
    /// The first comment's numeric id, the one the forge's REST API also uses (Axle's
    /// review findings are keyed by it); `None` when the forge did not give one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<i64>,
    /// Who else commented in the thread (logins, in order, first page only): a reply from
    /// someone other than the first comment's author answers a finding.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repliers: Vec<String>,
    /// The thread's latest comment when it is not the first (a reply): a reviewer's new
    /// reply is new feedback, which `findings_note` keys on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<Comment>,
    /// The thread's latest replies (up to 20, oldest first, the first comment left out):
    /// where `review::blocking_rounds` looks for a verdict marker. Empty in an older
    /// snapshot, which then has only `last`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replies: Vec<Comment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Threads {
    pub items: Vec<Thread>,
    pub complete: bool,
}

impl Threads {
    /// Whether unresolved thread `t` re-raises a settled finding: a resolved thread its
    /// first comment's author opened earlier, with the same finding title (the first line
    /// with text, badge and markup left out; any case), sits on the same path, diff side and
    /// line, neither thread is outdated, and `settled_before(earlier, t)` says the earlier
    /// thread (its first comment) is known to have been resolved before `t` was opened (`t`'s
    /// first comment's time). GitHub marks a thread outdated once the lines under it change,
    /// so the lines are unchanged since the resolved thread was opened. GitHub gives no time
    /// a thread was resolved: Axle's record of a review request it posted, with the threads
    /// resolved in the read it decided on, is what shows it (see `PrSnapshot::re_raised`).
    /// Anything else (another finding on the same line, the same one worded differently, no
    /// such record) is not re-raised and blocks as usual. A re-raised thread is still shown,
    /// but it does not block on its own.
    pub fn re_raised(
        &self,
        t: &Thread,
        settled_before: impl Fn(&Comment, OffsetDateTime) -> bool,
    ) -> bool {
        if t.resolved || t.outdated {
            return false;
        }
        let (Some(path), Some(side), Some(line), Some(first)) =
            (&t.path, &t.side, t.line, &t.first)
        else {
            return false;
        };
        let Some(who) = &first.author else {
            return false;
        };
        let title = crate::delivery::github::findings::finding_title(&first.body);
        if title.is_empty() {
            return false;
        }
        self.items.iter().any(|o| {
            o.resolved
                && !o.outdated
                && o.path.as_ref() == Some(path)
                && o.side.as_ref() == Some(side)
                && o.line == Some(line)
                && o.first.as_ref().is_some_and(|c| {
                    c.created_at < first.created_at
                        && crate::delivery::github::findings::finding_title(&c.body)
                            .eq_ignore_ascii_case(&title)
                        && c.author
                            .as_ref()
                            .is_some_and(|a| a.login.eq_ignore_ascii_case(&who.login))
                        && settled_before(c, first.created_at)
                })
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conversation {
    pub comments: Vec<Comment>,
    pub complete: bool,
}

/// Everything the engine read about one change request at one moment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrSnapshot {
    pub repo: ForgeRepo,
    pub change: ChangeRequest,
    pub checks: Checks,
    pub reviews: Reviews,
    pub threads: Threads,
    pub conversation: Conversation,
    #[serde(with = "time::serde::rfc3339")]
    pub taken_at: OffsetDateTime,
    /// When the forge read this snapshot came from started (the page of PRs, or the one PR,
    /// was asked for), at or before `taken_at`: a batch read is fetched once and then turned
    /// into snapshots one PR at a time, so `taken_at` can be later than the data. `None`:
    /// not recorded (an older snapshot); `read_from` then falls back to `taken_at`.
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub read_started_at: Option<OffsetDateTime>,
    pub observed_with: String,
    /// Releases and deployments read for a merged PR (`None`: not read).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<DeliveryView>,
    /// Whether a merged PR whose stack walk does not reach the default branch landed there
    /// anyway (`None`: not checked). See `LandingView`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landing: Option<LandingView>,
    /// Facts observer extensions attached, by extension key (see `ObserverExtension`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, serde_json::Value>,
    /// The error class of each extension that failed on this read; its key is absent from
    /// `extra`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_errors: BTreeMap<String, String>,
    /// Where the change request stands in its target branch's merge queue (`None`: not
    /// read). See `merge_queue`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_queue: Option<super::merge_queue::MergeQueueView>,
    /// The repository's default branch head and its checks, read in the same forge query as
    /// the PR (`None`: not read). See `MainView`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main: Option<MainView>,
    /// The forge stack the change request belongs to, as last read (`None`: not read, or the
    /// forge has no stacks). See `StackView`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<StackView>,
    /// The moment each field group is known to be at least as new as. A full read stamps
    /// every field with its start (`mark_full_read`); a webhook patch moves only the fields
    /// it wrote. A field absent here is as fresh as the full read (`fresh_at`).
    #[serde(
        default,
        with = "fresh_serde",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub fresh: BTreeMap<SnapField, OffsetDateTime>,
    /// Fields known to be out of date (an ordering conflict, a patch its payload could not
    /// fill): a rule that needs one waits for a read.
    #[serde(default, skip_serializing_if = "FieldSet::is_empty")]
    pub stale: FieldSet,
    /// The patches applied since the last full read, oldest first, at most
    /// `PATCH_HISTORY_MAX` (`record_patch`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patches: Vec<AppliedPatch>,
    /// When the last patch was applied (`None`: none since the last full read).
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub patched_at: Option<OffsetDateTime>,
}

/// What the forge's stack list said about one change request when it was read. Kept in the
/// snapshot JSON; a PR item (which does not read stacks) carries the stored one, so
/// `read_at` says how old it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackView {
    #[serde(with = "time::serde::rfc3339")]
    pub read_at: OffsetDateTime,
    /// `None`: the forge's full list holds no stack with this change request in it.
    pub membership: Option<StackMembership>,
    /// The first read that showed this `membership`, kept while later reads show the same
    /// (`None` from before it was recorded: `read_at` stands in). `stack_register` keys its
    /// actions on it, so an unchanged stack keeps its key and a changed one gets a new one.
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub since: Option<OffsetDateTime>,
}

impl StackView {
    /// When this membership was first read.
    pub fn since(&self) -> OffsetDateTime {
        self.since.unwrap_or(self.read_at)
    }
}

/// A change request's place in a forge-registered stack (a GitHub stack).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackMembership {
    /// The stack's number, which the forge's write calls address.
    pub number: i64,
    /// 1 for the bottom change request (the one targeting the trunk), `size` for the top.
    pub position: usize,
    pub size: usize,
    /// The stack is still open (`false` once all of it merged or it was closed).
    pub open: bool,
    /// Every member, bottom to top, merged ones included.
    pub members: Vec<i64>,
}

impl StackMembership {
    /// Of the forge's stacks (`(number, open, members bottom to top)`), the one holding
    /// `number`: an open one before a closed one, else the first in the given order.
    pub fn find<'a>(
        stacks: impl IntoIterator<Item = (i64, bool, &'a [i64])>,
        number: i64,
    ) -> Option<Self> {
        let mut found: Option<Self> = None;
        for (stack, open, members) in stacks {
            let Some(at) = members.iter().position(|m| *m == number) else {
                continue;
            };
            if found.as_ref().is_some_and(|f| f.open || !open) {
                continue;
            }
            found = Some(Self {
                number: stack,
                position: at + 1,
                size: members.len(),
                open,
                members: members.to_vec(),
            });
        }
        found
    }
}

/// The default branch's head commit and its checks, as one forge read saw them together
/// with the PR. It is never carried from an older read, so it is exactly as old as the
/// snapshot that holds it: `ci_note` holds a CI-failure wake while it shows the PR's failing
/// checks failing on main too ("main is red").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MainView {
    pub branch: String,
    pub sha: String,
    /// `required` comes from the default branch's protection rule and active rulesets.
    pub checks: Checks,
    /// Every check name the default branch's protection rule and active rulesets require,
    /// whether or not it has reported on this head yet (`checks` only holds the ones that did).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required: Vec<String>,
}

impl MainView {
    /// The required checks when the protection rule or rulesets name any, else every check.
    fn counted(&self) -> impl Iterator<Item = &Check> {
        let required = &self.required;
        self.checks
            .items
            .iter()
            .filter(move |c| required.is_empty() || required.iter().any(|name| name == &c.name))
    }

    /// The names of the counted checks failing on main's head: main is red while any is.
    pub fn failing(&self) -> Vec<&str> {
        self.counted()
            .filter(|c| c.state == CheckState::Failing)
            .map(|c| c.name.as_str())
            .collect()
    }

    pub fn is_red(&self) -> bool {
        self.checks.complete && !self.failing().is_empty()
    }

    /// Main's head is green on positive evidence: its combined status settled to success,
    /// or the protection rule requires checks and every one of them reported on this head,
    /// read in full, and finished without failing. A head whose CI has not reported (no
    /// rollup, no checks), or whose required checks have not all reported or still run, is
    /// not green. Incomplete check or ruleset evidence cannot establish a green state even
    /// when the reported rollup passes.
    pub fn is_green(&self) -> bool {
        if self.checks.complete && self.checks.rollup == CheckRollup::Passing {
            return true;
        }
        self.checks.complete && !self.required.is_empty() && self.required_settled_ok()
    }

    /// Main is fixed for a hold of `held` (the checks that failed on both): green
    /// (`is_green`), or, read in full and not red, every required check and every one of
    /// `held` reported on main's head and finished without failing there.
    pub fn is_fixed(&self, held: &[&str]) -> bool {
        self.is_green()
            || (self.checks.complete
                && !self.is_red()
                && !held.is_empty()
                && self.required_settled_ok()
                && held.iter().all(|h| self.settled_ok(h)))
    }

    /// Every check the protection rule requires reported and finished without failing
    /// (true when it requires none).
    fn required_settled_ok(&self) -> bool {
        self.required.iter().all(|r| self.settled_ok(r))
    }

    /// Whether `name` reported on main's head and finished without failing.
    pub fn settled_ok(&self, name: &str) -> bool {
        self.checks
            .items
            .iter()
            .any(|c| c.name == name && settled_ok(c))
    }
}

/// A check that finished without failing.
fn settled_ok(c: &Check) -> bool {
    matches!(
        c.state,
        CheckState::Passing | CheckState::Neutral | CheckState::Skipped
    )
}

word_enum!(
    /// A deployment's latest status, reduced.
    DeployState {
        Success => "success",
        Failed => "failed",
        Pending => "pending",
    }
);

/// A release or tag as the forge lists it, with whether it contains the PR's merge commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseSeen {
    /// `release:<id>` or `tag:<name>`.
    pub id: String,
    pub tag: String,
    pub draft: bool,
    pub prerelease: bool,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub published_at: Option<OffsetDateTime>,
    /// `None`: not compared yet.
    pub contains: Option<bool>,
}

/// A deployment with its latest status, and whether its commit contains the merge commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentSeen {
    /// `deployment:<id>`.
    pub id: String,
    pub environment: String,
    pub sha: String,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    pub state: DeployState,
    pub url: Option<String>,
    pub contains: Option<bool>,
}

/// What the observer read about where a merged PR went.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryView {
    #[serde(with = "time::serde::rfc3339")]
    pub read_at: OffsetDateTime,
    /// Oldest first; `None`: not read (no GitHub release source, or the forge cannot).
    pub releases: Option<Vec<ReleaseSeen>>,
    /// Oldest first; `None`: not read.
    pub deployments: Option<Vec<DeploymentSeen>>,
    /// The error class when reading the releases (the list or a compare) failed on this
    /// read; `releases` then holds what was read before the failure, if anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub releases_error: Option<String>,
    /// The error class when reading the deployments (the list or a compare) failed on this
    /// read; `deployments` then holds what was read before the failure, if anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployments_error: Option<String>,
    /// The commit the releases and deployments were compared with: where the PR's work
    /// landed on the default branch (for a stacked follower, its parent's merge commit).
    /// The compares are reused only for the same commit. `None` on views read before it was
    /// kept: those compared the PR's own merge commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
}

/// Where a merged change request that did not merge into the default branch went, as the
/// observer read it from the forge: whether the default branch contains its merge commit
/// (a parent PR the engine never observed merged it there, or a merge queue landed it while
/// its base still named the parent's branch), and the PR that merged its target branch into
/// the default branch (a squash or rebase merge of that parent rewrites the commits, so the
/// containment is false yet the work landed with it).
///
/// It describes `commit` against `default_branch` only: a snapshot with another merge commit
/// or default branch ignores it. Containment only moves from false to true, so the observer
/// reads it again while it is not true and stops once it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandingView {
    #[serde(with = "time::serde::rfc3339")]
    pub read_at: OffsetDateTime,
    /// The change request's own merge commit, the one checked.
    pub commit: String,
    pub default_branch: String,
    /// The default branch contains `commit`; `None`: not answered (`error`, or the forge
    /// cannot compare).
    pub contained: Option<bool>,
    /// The change request whose source branch is the one this one merged into and which
    /// merged into the default branch, the latest such (`None`: none found or not read).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<LandedVia>,
    /// The error class of the read that failed on this check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A change request that merged a branch into the default branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandedVia {
    pub number: i64,
    pub merge_commit_sha: Option<String>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub merged_at: Option<OffsetDateTime>,
}

impl LandingView {
    /// Whether this view describes `s` as it is now: the same merge commit and default branch.
    pub fn describes(&self, s: &PrSnapshot) -> bool {
        s.change
            .merge_commit_sha
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case(&self.commit))
            && s.change.default_branch.as_deref() == Some(self.default_branch.as_str())
    }
}

/// The engine mark (its `rule` column, followed by `#<round>#<unix seconds>`) the engine
/// writes once it posted a review request: `{"posted_head", "posted_round", "settled"}`,
/// timed by the mark's `created_at`. It is the engine's own record that it asked, and of
/// which threads were resolved when it decided to, which a request comment cannot give:
/// anyone can copy one, and a thread outdated then may be current again later
/// (`PrSnapshot::re_raised`).
pub const POSTED_REQUEST_MARK: &str = "review_round.posted";
/// The head a `POSTED_REQUEST_MARK` asked for.
pub const POSTED_HEAD: &str = "posted_head";
/// The round a `POSTED_REQUEST_MARK` asked for.
pub const POSTED_ROUND: &str = "posted_round";
/// The first comment ids of the threads resolved (and not outdated) in the read a
/// `POSTED_REQUEST_MARK`'s request was decided on.
pub const POSTED_SETTLED: &str = "settled";

/// The first comment ids of `s`'s threads that are resolved and not outdated: what a
/// `POSTED_REQUEST_MARK` records as settled.
pub fn settled_threads(s: &PrSnapshot) -> Vec<String> {
    s.threads
        .items
        .iter()
        .filter(|t| t.resolved && !t.outdated)
        .filter_map(|t| t.first.as_ref().map(|c| c.id.clone()))
        .collect()
}

/// The `rule` column and detail of the `POSTED_REQUEST_MARK` for a request for round `round`
/// on `head`, posted at `at` and decided on a read where the threads `settled` were
/// resolved: one mark per post, a re-request included.
pub fn posted_request_mark(
    head: &str,
    round: i64,
    at: OffsetDateTime,
    settled: &[String],
) -> (String, serde_json::Value) {
    (
        format!("{POSTED_REQUEST_MARK}#{round}#{}", at.unix_timestamp()),
        serde_json::json!({ POSTED_HEAD: head, POSTED_ROUND: round, POSTED_SETTLED: settled }),
    )
}

/// A `POSTED_REQUEST_MARK` as the store gives it back, for tests.
#[cfg(test)]
pub fn posted_mark(head: &str, at: OffsetDateTime, settled: &[&str]) -> store::EngineMark {
    let settled: Vec<String> = settled.iter().map(|s| s.to_string()).collect();
    let (rule, detail) = posted_request_mark(head, 2, at, &settled);
    store::EngineMark {
        key: store::PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: "acme/web".into(),
            number: 7,
        },
        head_sha: head.into(),
        rule,
        detail,
        created_at: at,
    }
}

impl PrSnapshot {
    /// Whether unresolved thread `t` re-raises a settled finding (`Threads::re_raised`),
    /// with the engine's records of the review requests it posted (`POSTED_REQUEST_MARK` in
    /// `marks`, the PR's engine marks) as the proof that the earlier thread was resolved
    /// before `t` was opened: a request posted before `t` whose read had the earlier thread
    /// resolved. Neither a request comment (anyone can copy one) nor the request alone (a
    /// thread outdated then may be current again later) proves it, so without such a
    /// record the thread blocks.
    pub fn re_raised(&self, t: &Thread, marks: &[store::EngineMark]) -> bool {
        let posted: Vec<(OffsetDateTime, Vec<&str>)> = marks
            .iter()
            .filter(|m| m.rule.starts_with(POSTED_REQUEST_MARK))
            .map(|m| {
                let settled = m
                    .detail
                    .get(POSTED_SETTLED)
                    .and_then(|v| v.as_array())
                    .map(|ids| ids.iter().filter_map(|id| id.as_str()).collect())
                    .unwrap_or_default();
                (m.created_at, settled)
            })
            .collect();
        self.threads.re_raised(t, |earlier, to| {
            posted.iter().any(|(at, settled)| {
                earlier.created_at < *at && *at < to && settled.contains(&earlier.id.as_str())
            })
        })
    }

    /// The unresolved threads that block (outdated ones included), and how many unresolved
    /// threads are re-raised (`re_raised`, with the PR's engine `marks`) and so do not.
    pub fn open_thread_counts(&self, marks: &[store::EngineMark]) -> (usize, usize) {
        let open = self.threads.items.iter().filter(|t| !t.resolved);
        let re_raised = open.clone().filter(|t| self.re_raised(t, marks)).count();
        (open.count() - re_raised, re_raised)
    }

    /// Whether any unresolved thread could be re-raised were Axle's request in between
    /// proven: when not, nothing needs the PR's engine marks to tell.
    pub fn may_re_raise(&self) -> bool {
        self.threads
            .items
            .iter()
            .any(|t| self.threads.re_raised(t, |_: &Comment, _| true))
    }

    /// The moment the forge data is known to be at least as new as: when its read started
    /// (`read_started_at`), else `taken_at`. A fact that changed after it (a thread
    /// resolved, a task completed) may not be in this snapshot.
    pub fn read_from(&self) -> OffsetDateTime {
        self.read_started_at
            .map_or(self.taken_at, |r| r.min(self.taken_at))
    }

    /// When field group `f` is known to be at least as new as: its `fresh` stamp, else
    /// `read_from()` (the full read's start; `taken_at` on a snapshot without one), so a
    /// snapshot stored before freshness was kept is fresh everywhere as of its read.
    pub fn fresh_at(&self, f: SnapField) -> OffsetDateTime {
        self.fresh
            .get(&f)
            .copied()
            .unwrap_or_else(|| self.read_from())
    }

    /// Marks this snapshot as a full read that started at `started`: every field fresh at
    /// `started`, nothing stale, no patches.
    pub fn mark_full_read(&mut self, started: OffsetDateTime) {
        self.fresh = FieldSet::ALL.iter().map(|f| (f, started)).collect();
        self.stale = FieldSet::EMPTY;
        self.patches.clear();
        self.patched_at = None;
    }

    /// Records patch `p` as applied: `patched_at` moves to its `received_at`, and only the
    /// newest `PATCH_HISTORY_MAX` patches are kept.
    pub fn record_patch(&mut self, p: AppliedPatch) {
        self.patched_at = Some(
            self.patched_at
                .map_or(p.received_at, |t| t.max(p.received_at)),
        );
        self.patches.push(p);
        let lost = trim_patches(&mut self.patches);
        self.stale = self.stale.union(lost);
    }

    /// The landing view that describes this snapshot (`LandingView::describes`).
    pub fn current_landing(&self) -> Option<&LandingView> {
        self.landing.as_ref().filter(|v| v.describes(self))
    }

    pub fn key(&self) -> store::PrKey {
        self.repo.key(self.change.number)
    }

    /// The JSON for `pr_snapshots.snapshot`.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).expect("a snapshot is plain data and always serializes")
    }

    pub fn from_stored(s: &store::StoredSnapshot) -> Result<Self, serde_json::Error> {
        serde_json::from_value(s.snapshot.clone())
    }

    /// The fact extension `key` attached, read as `T`; `None` when absent or of another
    /// shape.
    pub fn extra<T: serde::de::DeserializeOwned>(&self, key: &str) -> Option<T> {
        self.extra
            .get(key)
            .and_then(|v| serde_json::from_value(v.clone()).ok())
    }
}

/// One group of snapshot fields: the unit a webhook patch writes, freshness is kept in and a
/// rule declares it needs (see the webhook-first engine design,
/// `docs/superpowers/specs/2026-12-15-webhook-first-engine-design.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapField {
    /// `change.state`, `merged_at`, `merge_commit_sha`.
    State,
    /// `change.draft`, `ready_at`.
    Draft,
    /// `change.head_sha`, `source_branch`, `patch_hash`, `files_listed`.
    Head,
    /// `change.base_sha`, `target_branch`, `default_branch`.
    Base,
    /// `change.title`, `body`, `author`, `opened_at`, `updated_at`.
    Meta,
    /// `change.merge_method`.
    MergeMethod,
    /// `change.commits`, `commits_complete`.
    Commits,
    /// `change.files`, `files_complete`.
    Files,
    /// `checks`.
    Checks,
    /// `change.mergeable`, `merge_state`.
    Mergeability,
    /// `reviews`.
    Reviews,
    /// `threads`.
    Threads,
    /// `conversation`.
    Conversation,
    /// `merge_queue`: the entry and its position.
    Queue,
    /// `merge_queue`: the last removal and its reason.
    QueueRemoval,
    /// `main`.
    Main,
    /// `stack`.
    Stack,
    /// `delivery` (releases and deployments).
    Delivery,
    /// `landing`.
    Landing,
}

impl SnapField {
    /// Every field group, in bit order.
    pub const ALL: [SnapField; 19] = [
        Self::State,
        Self::Draft,
        Self::Head,
        Self::Base,
        Self::Meta,
        Self::MergeMethod,
        Self::Commits,
        Self::Files,
        Self::Checks,
        Self::Mergeability,
        Self::Reviews,
        Self::Threads,
        Self::Conversation,
        Self::Queue,
        Self::QueueRemoval,
        Self::Main,
        Self::Stack,
        Self::Delivery,
        Self::Landing,
    ];

    /// The word serde writes.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::State => "state",
            Self::Draft => "draft",
            Self::Head => "head",
            Self::Base => "base",
            Self::Meta => "meta",
            Self::MergeMethod => "merge_method",
            Self::Commits => "commits",
            Self::Files => "files",
            Self::Checks => "checks",
            Self::Mergeability => "mergeability",
            Self::Reviews => "reviews",
            Self::Threads => "threads",
            Self::Conversation => "conversation",
            Self::Queue => "queue",
            Self::QueueRemoval => "queue_removal",
            Self::Main => "main",
            Self::Stack => "stack",
            Self::Delivery => "delivery",
            Self::Landing => "landing",
        }
    }

    /// The field group of `word`; `None` for a word this server does not know (one a newer
    /// server wrote).
    pub fn from_word(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.as_str() == word)
    }

    const fn bit(self) -> u32 {
        1 << (self as u32)
    }
}

/// A set of `SnapField`s, as a bitset. Serialized as the list of its words in bit order; a
/// word this server does not know is ignored when read, so a rolled-back server still reads
/// a newer snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct FieldSet(u32);

impl FieldSet {
    pub const EMPTY: FieldSet = FieldSet(0);
    pub const ALL: FieldSet = FieldSet((1 << SnapField::ALL.len()) - 1);

    pub const fn of(fields: &[SnapField]) -> Self {
        let mut bits = 0;
        let mut i = 0;
        while i < fields.len() {
            bits |= fields[i].bit();
            i += 1;
        }
        FieldSet(bits)
    }

    pub const fn contains(self, f: SnapField) -> bool {
        self.0 & f.bit() != 0
    }

    pub fn insert(&mut self, f: SnapField) {
        self.0 |= f.bit();
    }

    pub fn remove(&mut self, f: SnapField) {
        self.0 &= !f.bit();
    }

    pub const fn union(self, other: FieldSet) -> FieldSet {
        FieldSet(self.0 | other.0)
    }

    pub const fn intersection(self, other: FieldSet) -> FieldSet {
        FieldSet(self.0 & other.0)
    }

    pub const fn difference(self, other: FieldSet) -> FieldSet {
        FieldSet(self.0 & !other.0)
    }

    pub const fn is_empty(&self) -> bool {
        self.0 == 0
    }

    pub const fn len(&self) -> usize {
        self.0.count_ones() as usize
    }

    /// The fields in the set, in bit order.
    pub fn iter(self) -> impl Iterator<Item = SnapField> {
        SnapField::ALL
            .into_iter()
            .filter(move |f| self.contains(*f))
    }
}

impl FromIterator<SnapField> for FieldSet {
    fn from_iter<I: IntoIterator<Item = SnapField>>(iter: I) -> Self {
        let mut set = FieldSet::EMPTY;
        for f in iter {
            set.insert(f);
        }
        set
    }
}

impl Serialize for FieldSet {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(self.iter())
    }
}

impl<'de> Deserialize<'de> for FieldSet {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let words = Vec::<String>::deserialize(d)?;
        Ok(words
            .iter()
            .filter_map(|w| SnapField::from_word(w))
            .collect())
    }
}

/// The `fresh` map as JSON: field words to RFC 3339 times. A word this server does not know
/// is skipped when read (see `FieldSet`).
mod fresh_serde {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Deserializer, Serializer};
    use time::OffsetDateTime;
    use time::format_description::well_known::Rfc3339;

    use super::SnapField;

    pub fn serialize<S: Serializer>(
        map: &BTreeMap<SnapField, OffsetDateTime>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        use serde::ser::Error;
        let mut out = BTreeMap::new();
        for (f, at) in map {
            out.insert(f.as_str(), at.format(&Rfc3339).map_err(S::Error::custom)?);
        }
        s.collect_map(out)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<BTreeMap<SnapField, OffsetDateTime>, D::Error> {
        use serde::de::Error;
        let raw = BTreeMap::<String, String>::deserialize(d)?;
        let mut out = BTreeMap::new();
        for (word, at) in raw {
            let Some(f) = SnapField::from_word(&word) else {
                continue;
            };
            out.insert(
                f,
                OffsetDateTime::parse(&at, &Rfc3339).map_err(D::Error::custom)?,
            );
        }
        Ok(out)
    }
}

/// Keeps `patches` at most `PATCH_HISTORY_MAX` long by folding an entry into the one after
/// it: the oldest order-only entry (no field written or marked stale) that is not the
/// newest, else the oldest entry. The next entry takes its fields, stale marks and the
/// later of the two watermarks, so the newest entry is never dropped and a read in flight
/// still re-applies every field and the latest order since it started.
///
/// Returns the item fields (checks, reviews) whose patch lost its item to a fold: the next
/// entry is marked `folded` and stales them, so a read replays and judges no incomplete set.
pub(crate) fn trim_patches(patches: &mut Vec<AppliedPatch>) -> FieldSet {
    let mut lost = FieldSet::EMPTY;
    while patches.len() > PATCH_HISTORY_MAX {
        let last = patches.len() - 1;
        let i = patches[..last]
            .iter()
            .position(|p| p.fields.is_empty() && p.staled.is_empty())
            .unwrap_or(0);
        let gone = patches.remove(i);
        let next = &mut patches[i];
        next.fields = next.fields.union(gone.fields);
        next.staled = next.staled.union(gone.staled);
        next.updated_at = next.updated_at.max(gone.updated_at);
        let mut items = FieldSet::EMPTY;
        if gone.check.is_some() {
            items.insert(SnapField::Checks);
        }
        if gone.review.is_some() {
            items.insert(SnapField::Reviews);
        }
        if gone.folded || !items.is_empty() {
            next.folded = true;
            next.staled = next.staled.union(items);
            lost = lost.union(items);
        }
    }
    lost
}

/// How many applied patches a snapshot keeps (`PrSnapshot::record_patch`).
pub const PATCH_HISTORY_MAX: usize = 20;

/// A webhook patch applied to a stored snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedPatch {
    /// The forge's event name (`pull_request`, `check_run`).
    pub event: String,
    /// The delivery id (`X-GitHub-Delivery`), when the forge sent one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub received_at: OffsetDateTime,
    /// The payload's `updated_at`, when it carried one.
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub updated_at: Option<OffsetDateTime>,
    /// The field groups it wrote.
    pub fields: FieldSet,
    /// The field groups it marked stale (a full read that started before it keeps them
    /// stale).
    #[serde(default, skip_serializing_if = "FieldSet::is_empty")]
    pub staled: FieldSet,
    /// The check it wrote, as written (a full read judges this one item, not the others).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<Check>,
    /// The review it wrote: its node id and verdict, judged the same way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<(String, Verdict)>,
    /// The head the check or review was patched at: replayed or judged only at that head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// An older patch with a check or review was folded into this one (`trim_patches`): its
    /// item is lost, so the next read judges neither those items nor the shadow rollup.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub folded: bool,
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;

    fn person(login: &str, bot: bool) -> Person {
        Person {
            login: login.into(),
            bot,
        }
    }

    fn review(login: &str, verdict: Verdict, minute: u8) -> Review {
        Review {
            id: None,
            reviewer: person(login, false),
            access: Access::Unknown,
            verdict,
            head_sha: Some("aaa".into()),
            submitted_at: Some(
                datetime!(2026-12-09 10:00 UTC) + time::Duration::minutes(minute.into()),
            ),
            comments: None,
        }
    }

    #[test]
    fn authorless_reviews_stand_apart() {
        // Two deleted accounts: the second's approval does not replace the first's change
        // request, while a named reviewer's later approval still replaces their own.
        let reviews = Reviews {
            items: vec![
                review(GHOST_LOGIN, Verdict::ChangesRequested, 0),
                review("r", Verdict::ChangesRequested, 1),
                review(GHOST_LOGIN, Verdict::Approved, 2),
                review("r", Verdict::Approved, 3),
            ],
            complete: true,
        };
        let standing: Vec<_> = reviews
            .standing()
            .iter()
            .map(|r| (r.reviewer.login.as_str(), r.verdict))
            .collect();
        assert_eq!(
            standing,
            [
                (GHOST_LOGIN, Verdict::ChangesRequested),
                (GHOST_LOGIN, Verdict::Approved),
                ("r", Verdict::Approved),
            ]
        );
    }

    fn comment(id: &str) -> Comment {
        Comment {
            id: id.into(),
            author: Some(person("octo", false)),
            body: "looks off".into(),
            created_at: datetime!(2026-12-09 10:00 UTC),
            url: Some("https://example.test/c/1".into()),
            reply: None,
        }
    }

    fn snapshot() -> PrSnapshot {
        PrSnapshot {
            fresh: Default::default(),
            stale: Default::default(),
            patches: Vec::new(),
            patched_at: None,
            repo: ForgeRepo {
                forge: ForgeKind::Github,
                host: "github.com".into(),
                path: "acme/web".into(),
            },
            change: ChangeRequest {
                updated_at: None,
                number: 7,
                state: CrState::Merged,
                draft: false,
                title: "Add thing".into(),
                body: None,
                author: Some(person("octo", false)),
                source_branch: "feat/thing".into(),
                cross_repository: Some(false),
                target_branch: "main".into(),
                default_branch: Some("main".into()),
                head_sha: "aaa".into(),
                base_sha: "bbb".into(),
                mergeable: Some(true),
                merge_state: MergeState::Clean,
                commits: vec![Commit {
                    sha: "aaa".into(),
                    message: "feat: add thing".into(),
                    authors: vec!["octo".into()],
                }],
                commits_complete: true,
                files: vec![ChangedFile {
                    previous_path: None,
                    path: "src/a.rs".into(),
                    additions: 3,
                    deletions: 1,
                    change: "modified".into(),
                }],
                files_complete: true,
                files_listed: false,
                hunks: None,
                merge_hunks: None,
                merge_base_hunks: None,
                patch_hash: Some("deadbeef".into()),
                patch_failed_at: None,
                merge_commit_sha: Some("ccc".into()),
                merged_at: Some(datetime!(2026-12-09 11:00 UTC)),
                merge_method: Some(MergeMethod::Linear),
                opened_at: Some(datetime!(2026-12-09 9:00 UTC)),
                ready_at: None,
            },
            checks: Checks {
                rollup: CheckRollup::Passing,
                items: vec![Check {
                    name: "ci".into(),
                    source: Some("actions".into()),
                    state: CheckState::Passing,
                    required: true,
                    url: None,
                }],
                complete: true,
            },
            reviews: Reviews {
                items: vec![Review {
                    id: None,
                    reviewer: person("rev", false),
                    access: Access::Collaborator,
                    verdict: Verdict::Approved,
                    head_sha: Some("aaa".into()),
                    submitted_at: Some(datetime!(2026-12-09 10:30 UTC)),
                    comments: Some(0),
                }],
                complete: true,
            },
            threads: Threads {
                items: vec![Thread {
                    number: None,
                    repliers: Vec::new(),
                    resolved: false,
                    outdated: true,
                    side: None,
                    path: Some("src/a.rs".into()),
                    line: Some(12),
                    first: Some(comment("t1")),
                    last: None,
                    replies: Vec::new(),
                }],
                complete: true,
            },
            conversation: Conversation {
                comments: vec![comment("c1")],
                complete: false,
            },
            taken_at: datetime!(2026-12-09 12:00 UTC),
            read_started_at: None,
            observed_with: "env:AXL_GITHUB_TOKEN".into(),
            delivery: None,
            landing: None,
            extra: Default::default(),
            extra_errors: Default::default(),
            merge_queue: None,
            main: None,
            stack: None,
        }
    }

    #[test]
    fn snapshot_json_round_trip() {
        let original = snapshot();
        let json = original.to_json();
        let back: PrSnapshot = serde_json::from_value(json).unwrap();
        assert_eq!(back, original);
    }

    #[test]
    fn from_stored_reads_the_snapshot_column() {
        let s = snapshot();
        let stored = store::StoredSnapshot {
            key: s.key(),
            head_sha: "aaa".into(),
            base_sha: "bbb".into(),
            state: "merged".into(),
            draft: false,
            ci: "passing".into(),
            merge_state: "clean".into(),
            patch_hash: None,
            snapshot: s.to_json(),
            credential: "env:AXL_GITHUB_TOKEN".into(),
            taken_at: s.taken_at,
            revision: 0,
        };
        assert_eq!(PrSnapshot::from_stored(&stored).unwrap(), s);
    }

    #[test]
    fn old_snapshot_is_fresh_everywhere_at_taken_at() {
        let mut v = snapshot().to_json();
        let obj = v.as_object_mut().unwrap();
        for k in ["fresh", "stale", "patches", "patched_at"] {
            assert!(!obj.contains_key(k), "an empty {k} is not written");
        }
        obj.remove("read_started_at");
        obj["change"].as_object_mut().unwrap().remove("updated_at");
        obj["reviews"]["items"][0]
            .as_object_mut()
            .unwrap()
            .remove("id");
        let s: PrSnapshot = serde_json::from_value(v).unwrap();
        assert!(s.fresh.is_empty() && s.stale.is_empty() && s.patches.is_empty());
        assert_eq!(s.patched_at, None);
        assert_eq!(s.change.updated_at, None);
        assert_eq!(s.reviews.items[0].id, None);
        for f in SnapField::ALL {
            assert_eq!(s.fresh_at(f), s.taken_at, "{f:?}");
        }
    }

    #[test]
    fn a_full_read_stamps_every_field_and_patches_are_bounded() {
        let mut s = snapshot();
        let started = datetime!(2026-12-09 11:59 UTC);
        s.read_started_at = Some(started);
        s.stale = FieldSet::of(&[SnapField::Checks]);
        s.mark_full_read(started);
        assert_eq!(s.fresh.len(), SnapField::ALL.len());
        assert!(SnapField::ALL.into_iter().all(|f| s.fresh_at(f) == started));
        assert!(s.stale.is_empty());
        for i in 0..(PATCH_HISTORY_MAX as i64 + 5) {
            s.record_patch(AppliedPatch {
                event: "check_run".into(),
                delivery: Some(format!("d{i}")),
                received_at: started + time::Duration::seconds(i),
                updated_at: None,
                staled: FieldSet::EMPTY,
                check: None,
                review: None,
                head: None,
                folded: false,
                fields: FieldSet::of(&[SnapField::Checks]),
            });
        }
        assert_eq!(s.patches.len(), PATCH_HISTORY_MAX);
        assert_eq!(s.patches[0].delivery.as_deref(), Some("d5"));
        assert_eq!(
            s.patched_at,
            Some(started + time::Duration::seconds(PATCH_HISTORY_MAX as i64 + 4))
        );
        s.fresh
            .insert(SnapField::Checks, datetime!(2026-12-09 12:30 UTC));
        let back: PrSnapshot = serde_json::from_value(s.to_json()).unwrap();
        assert_eq!(back, s);
        assert_eq!(
            back.fresh_at(SnapField::Checks),
            datetime!(2026-12-09 12:30 UTC)
        );
        // A full read starts over.
        s.mark_full_read(datetime!(2026-12-09 13:00 UTC));
        assert!(s.patches.is_empty() && s.patched_at.is_none());
    }

    #[test]
    fn field_set_serde_round_trip() {
        let set = FieldSet::of(&[
            SnapField::Reviews,
            SnapField::State,
            SnapField::QueueRemoval,
        ]);
        let json = serde_json::to_value(set).unwrap();
        assert_eq!(
            json,
            serde_json::json!(["state", "reviews", "queue_removal"])
        );
        assert_eq!(serde_json::from_value::<FieldSet>(json).unwrap(), set);
        let all = serde_json::to_value(FieldSet::ALL).unwrap();
        assert_eq!(all.as_array().unwrap().len(), SnapField::ALL.len());
        assert_eq!(
            serde_json::from_value::<FieldSet>(all).unwrap(),
            FieldSet::ALL
        );
        assert_eq!(FieldSet::ALL.iter().collect::<Vec<_>>(), SnapField::ALL);
        assert_eq!(FieldSet::ALL.len(), SnapField::ALL.len());
        // A word from a newer server is skipped, not an error.
        let newer: FieldSet =
            serde_json::from_value(serde_json::json!(["checks", "later"])).unwrap();
        assert_eq!(newer, FieldSet::of(&[SnapField::Checks]));
        // Each field's word is serde's word.
        for f in SnapField::ALL {
            assert_eq!(
                serde_json::to_value(f).unwrap(),
                serde_json::json!(f.as_str())
            );
            assert_eq!(SnapField::from_word(f.as_str()), Some(f));
        }
        let mut s = FieldSet::EMPTY;
        s.insert(SnapField::Main);
        assert!(s.contains(SnapField::Main) && !s.contains(SnapField::Stack));
        s.remove(SnapField::Main);
        assert!(s.is_empty());
        assert_eq!(
            FieldSet::ALL
                .difference(FieldSet::of(&[SnapField::State]))
                .len(),
            SnapField::ALL.len() - 1
        );
    }

    #[test]
    fn stack_membership_from_the_forge_list() {
        let open: &[i64] = &[339, 343, 345];
        let closed: &[i64] = &[300, 343];
        // A closed stack listed first still loses to the open one holding the PR.
        let m = StackMembership::find([(340, false, closed), (347, true, open)], 343).unwrap();
        assert_eq!(
            m,
            StackMembership {
                number: 347,
                position: 2,
                size: 3,
                open: true,
                members: vec![339, 343, 345],
            }
        );
        let bottom = StackMembership::find([(347, true, open)], 339).unwrap();
        assert_eq!((bottom.position, bottom.size), (1, 3));
        let merged = StackMembership::find([(340, false, closed)], 300).unwrap();
        assert!(!merged.open);
        assert_eq!(StackMembership::find([(347, true, open)], 1), None);
    }

    #[test]
    fn snapshot_without_stack_field_reads_as_unread() {
        let mut v = snapshot().to_json();
        v.as_object_mut().unwrap().remove("stack");
        let s: PrSnapshot = serde_json::from_value(v).unwrap();
        assert_eq!(s.stack, None);
        let mut with = snapshot();
        with.stack = Some(StackView {
            read_at: with.taken_at,
            membership: None,
            since: None,
        });
        let back: PrSnapshot = serde_json::from_value(with.to_json()).unwrap();
        assert_eq!(back, with);
    }

    /// Every variant: serde's word is `as_str()`.
    fn assert_words<T: Serialize + Copy>(all: &[(T, &str, &'static str)]) {
        for (v, expected, as_str) in all {
            assert_eq!(as_str, expected);
            assert_eq!(
                serde_json::to_value(v).unwrap(),
                serde_json::json!(expected)
            );
        }
    }

    #[test]
    fn enum_words_are_neutral() {
        assert_eq!(MergeState::Unstable.as_str(), "unstable");
        assert_eq!(CheckRollup::None.as_str(), "none");
        assert_eq!(CrState::Merged.as_str(), "merged");
        assert_words(&[(ForgeKind::Github, "github", ForgeKind::Github.as_str())]);
        assert_words(&[
            (CrState::Open, "open", CrState::Open.as_str()),
            (CrState::Merged, "merged", CrState::Merged.as_str()),
            (CrState::Closed, "closed", CrState::Closed.as_str()),
        ]);
        assert_words(&[
            (MergeState::Clean, "clean", MergeState::Clean.as_str()),
            (MergeState::Behind, "behind", MergeState::Behind.as_str()),
            (
                MergeState::Conflict,
                "conflict",
                MergeState::Conflict.as_str(),
            ),
            (MergeState::Blocked, "blocked", MergeState::Blocked.as_str()),
            (
                MergeState::Unstable,
                "unstable",
                MergeState::Unstable.as_str(),
            ),
            (MergeState::Unknown, "unknown", MergeState::Unknown.as_str()),
        ]);
        assert_words(&[
            (
                MergeMethod::MergeCommit,
                "merge_commit",
                MergeMethod::MergeCommit.as_str(),
            ),
            (MergeMethod::Squash, "squash", MergeMethod::Squash.as_str()),
            (MergeMethod::Rebase, "rebase", MergeMethod::Rebase.as_str()),
            (MergeMethod::Linear, "linear", MergeMethod::Linear.as_str()),
        ]);
        assert_words(&[
            (
                CheckRollup::Passing,
                "passing",
                CheckRollup::Passing.as_str(),
            ),
            (
                CheckRollup::Pending,
                "pending",
                CheckRollup::Pending.as_str(),
            ),
            (
                CheckRollup::Failing,
                "failing",
                CheckRollup::Failing.as_str(),
            ),
            (CheckRollup::None, "none", CheckRollup::None.as_str()),
        ]);
        assert_words(&[
            (CheckState::Pending, "pending", CheckState::Pending.as_str()),
            (CheckState::Passing, "passing", CheckState::Passing.as_str()),
            (CheckState::Failing, "failing", CheckState::Failing.as_str()),
            (CheckState::Neutral, "neutral", CheckState::Neutral.as_str()),
            (CheckState::Skipped, "skipped", CheckState::Skipped.as_str()),
        ]);
        assert_words(&[
            (Verdict::Approved, "approved", Verdict::Approved.as_str()),
            (
                Verdict::ChangesRequested,
                "changes_requested",
                Verdict::ChangesRequested.as_str(),
            ),
            (Verdict::Commented, "commented", Verdict::Commented.as_str()),
        ]);
        assert_words(&[
            (Access::Owner, "owner", Access::Owner.as_str()),
            (Access::Member, "member", Access::Member.as_str()),
            (
                Access::Collaborator,
                "collaborator",
                Access::Collaborator.as_str(),
            ),
            (
                Access::Contributor,
                "contributor",
                Access::Contributor.as_str(),
            ),
            (Access::None, "none", Access::None.as_str()),
            (Access::Unknown, "unknown", Access::Unknown.as_str()),
        ]);
    }

    #[test]
    fn absent_optional_timestamps_decode_as_none() {
        let mut json = snapshot().to_json();
        json["change"].as_object_mut().unwrap().remove("merged_at");
        json["reviews"]["items"][0]
            .as_object_mut()
            .unwrap()
            .remove("submitted_at");
        let back: PrSnapshot = serde_json::from_value(json).unwrap();
        assert_eq!(back.change.merged_at, None);
        assert_eq!(back.reviews.items[0].submitted_at, None);
    }

    #[test]
    fn old_snapshot_without_delivery_or_extra_decodes() {
        let mut json = snapshot().to_json();
        let obj = json.as_object_mut().unwrap();
        assert!(!obj.contains_key("extra"), "an empty map is not written");
        obj.remove("delivery");
        let back: PrSnapshot = serde_json::from_value(json).unwrap();
        assert_eq!(back.delivery, None);
        assert!(back.extra.is_empty() && back.extra_errors.is_empty());
    }

    #[test]
    fn extra_reads_typed() {
        let mut s = snapshot();
        s.extra
            .insert("acme".into(), serde_json::json!({ "plan": "pro" }));
        #[derive(serde::Deserialize, PartialEq, Debug)]
        struct Plan {
            plan: String,
        }
        assert_eq!(s.extra::<Plan>("acme"), Some(Plan { plan: "pro".into() }));
        assert_eq!(s.extra::<u32>("acme"), None);
        assert_eq!(s.extra::<Plan>("other"), None);
    }

    #[test]
    fn old_snapshot_without_comment_count_decodes() {
        let mut json = snapshot().to_json();
        json["reviews"]["items"][0]
            .as_object_mut()
            .unwrap()
            .remove("comments");
        let back: PrSnapshot = serde_json::from_value(json).unwrap();
        assert_eq!(back.reviews.items[0].comments, None);
    }

    #[test]
    fn forge_kind_parses_from_its_word() {
        assert_eq!("github".parse::<ForgeKind>(), Ok(ForgeKind::Github));
        assert!("gitlab".parse::<ForgeKind>().is_err());
    }

    #[test]
    fn repo_key_uses_neutral_names() {
        let repo = ForgeRepo {
            forge: ForgeKind::Github,
            host: "github.com".into(),
            path: "acme/web".into(),
        };
        assert_eq!(
            repo.key(7),
            store::PrKey {
                forge: "github".into(),
                host: "github.com".into(),
                repo_path: "acme/web".into(),
                number: 7,
            }
        );
    }

    fn thread(who: &str, minute: u8, line: i64, resolved: bool, outdated: bool) -> Thread {
        Thread {
            resolved,
            outdated,
            path: Some("src/a.rs".into()),
            line: Some(line),
            side: Some("RIGHT".into()),
            first: Some(Comment {
                id: format!("c{minute}"),
                author: Some(person(who, true)),
                body: "finding".into(),
                created_at: datetime!(2026-12-09 10:00 UTC)
                    + time::Duration::minutes(minute.into()),
                url: None,
                reply: None,
            }),
            number: None,
            repliers: Vec::new(),
            last: None,
            replies: Vec::new(),
        }
    }

    #[test]
    fn a_finding_on_a_resolved_threads_unchanged_line_is_re_raised() {
        let threads = |items: Vec<Thread>| Threads {
            items,
            complete: true,
        };
        // Recorded settled at 10:03, between the threads opened at 10:00 and 10:05.
        let asked = |earlier: &Comment, to: OffsetDateTime| {
            let at = datetime!(2026-12-09 10:03 UTC);
            earlier.created_at < at && at < to
        };
        let settled = thread("codex[bot]", 0, 10, true, false);
        let again = thread("Codex[bot]", 5, 10, false, false);
        let t = threads(vec![settled.clone(), again.clone()]);
        assert!(t.re_raised(&again, asked));
        assert!(!t.re_raised(&settled, asked));
        // Not known settled in between: the earlier thread may have been resolved after.
        assert!(!t.re_raised(&again, |_: &Comment, _| false));
        // Another line or diff side, an outdated resolved thread (its lines changed),
        // another author, another finding title, or a resolved thread opened later: not
        // re-raised, so it blocks.
        let other_line = thread("codex[bot]", 5, 11, false, false);
        assert!(!threads(vec![settled.clone(), other_line.clone()]).re_raised(&other_line, asked));
        let mut left = again.clone();
        left.side = Some("LEFT".into());
        assert!(!threads(vec![settled.clone(), left.clone()]).re_raised(&left, asked));
        let mut sideless = again.clone();
        sideless.side = None;
        assert!(!threads(vec![settled.clone(), sideless.clone()]).re_raised(&sideless, asked));
        let changed = thread("codex[bot]", 0, 10, true, true);
        assert!(!threads(vec![changed, again.clone()]).re_raised(&again, asked));
        let human = thread("mario", 5, 10, false, false);
        assert!(!threads(vec![settled.clone(), human.clone()]).re_raised(&human, asked));
        let mut reworded = again.clone();
        if let Some(c) = reworded.first.as_mut() {
            c.body = "**Another problem**".into();
        }
        assert!(!threads(vec![settled.clone(), reworded.clone()]).re_raised(&reworded, asked));
        let later = thread("codex[bot]", 9, 10, true, false);
        assert!(!threads(vec![later, again.clone()]).re_raised(&again, asked));
    }

    #[test]
    fn a_fold_that_loses_a_check_stales_the_checks() {
        let mut s = crate::delivery::engine::review::tests::snapshot("aaa");
        let at = datetime!(2026-12-09 12:00 UTC);
        for i in 0..21 {
            s.record_patch(AppliedPatch {
                event: "check_run".into(),
                delivery: None,
                received_at: at + time::Duration::seconds(i),
                updated_at: None,
                fields: FieldSet::of(&[SnapField::Checks]),
                staled: FieldSet::EMPTY,
                check: Some(Check {
                    name: format!("job{i}"),
                    source: None,
                    state: CheckState::Passing,
                    required: false,
                    url: None,
                }),
                review: None,
                head: Some("aaa".into()),
                folded: false,
            });
        }
        assert_eq!(s.patches.len(), PATCH_HISTORY_MAX);
        assert!(s.patches[0].folded);
        assert!(s.patches[0].staled.contains(SnapField::Checks));
        assert!(s.stale.contains(SnapField::Checks));
        assert!(!s.stale.contains(SnapField::Reviews));
    }
}
