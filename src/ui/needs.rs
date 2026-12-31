//! "Needs you": everything waiting on the human. On the board and the overview it is one
//! line counting each kind that opens into one compact row per card (`_needs_you.html`);
//! `/ui/needs` shows the full cards grouped by kind (`needs.html`). Its length is the top
//! bar's "N need you" count.
//!
//! A card is one of:
//! - a work request from another agent (a `requested` task), with Approve, Decline and Reply;
//! - a plan awaiting approval (a `planning` task whose plan is `submitted`), with Approve and
//!   Request changes inline;
//! - a task blocked waiting on the human ("Blocked on you"), with what would unblock it and a
//!   reply box that posts into the task's thread;
//! - a task in `review` (awaiting the coordinator or the human);
//! - a delivering task whose PR fails CI, closed unmerged or merged elsewhere (when every
//!   PR closed unmerged, after `PR_CLOSED_GRACE`, with Complete anyway, Back to open and
//!   Cancel);
//! - a project with Released on whose merged tasks wait for a release it never records
//!   ("No releases", one card per project, with Turn off Released;
//!   `service::delivery::stuck::no_release_projects`);
//! - a claimed or delivering task whose open PR has conflicted with its base for its
//!   project's grace period ("PR conflict"; its agent was told at once);
//! - two open PRs in a project that have changed the same files for that long ("PR
//!   overlap", naming both PRs and the shared files);
//! - an open task whose open PR reached its project's `review.max_rounds` ("Review cap
//!   reached", with a link to the PR);
//! - a claimed or delivering task whose open PR was removed from its merge queue at least
//!   twice in 24 hours at its current head ("Repeated queue removals");
//! - an open follow-up subtask on a PR (`service::delivery::followup`) that no agent has
//!   claimed for its project's `work.followup_owner_grace` ("PR needs a fixer"; folded into
//!   a card already about the same PR, such as CI failing, PR conflict or review cap);
//! - a stalled delegation or claimed task: no activity for its project's `work.stall_minutes`
//!   ("Stalled", with Re-dispatch, Release and Dismiss);
//! - a held task whose holder went quiet for its grace period ("Stale holder", with
//!   Release): blocked and not waiting on the human, or in review or delivering with a PR
//!   that conflicts or fails CI. Its line says whether `work.stall_release_hours` releases it
//!   and when; a Release that would leave unpushed work behind says so in its dialog;
//! - an unarchived human-due message at or above its project's `needs_you.min_importance`
//!   (high by default; the owner's setting for mail with no project), or one asking a
//!   question with quick replies whatever its importance (plans excluded: they have their own
//!   card), read with a peek that marks nothing delivered.
//!
//! Each kind has a class (`Need::class`). A Decision shows at once. A Problem (CI failing,
//! PR closed unmerged, merged elsewhere, PR conflict, PR overlap, stalled, stale holder, review) is its
//! agent's to fix first and shows only once it has lasted `escalate_after(kind)`, counted
//! from when the problem started; "waiting" counts from that start too. A review of a task
//! the human created is a Decision. Cards still inside their grace period are not built, so
//! no count includes them. A blocked task that waits on a task with a Decision card folds
//! into that card ("Also unblocks").

use super::components::{Nav, Shell};
use askama::Template;
use axum::Extension;
use axum::extract::State;
use axum::response::Response;
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

use super::SessionCtx;
use super::activity::{ReplyTarget, reply_target};
use super::views::{Labels, ProjectLabel, UiResult, html};
use crate::domain::ProjectId;
use crate::domain::{
    Actor, Message, MessageKind, PlanState, Priority, Task, TaskEvent, TaskEventKind, TaskId,
    TaskStatus, TurnState, WaitingOn,
};
use crate::http::AppState;
use crate::service::settings;
use crate::settings::Effective;
use crate::store::{PendingChange, StoreResult, TaskFilter};

/// Most messages of each importance the strip looks at.
const MESSAGE_LIMIT: u32 = 100;
/// Characters of a plan or message shown on its card.
const PREVIEW: usize = 280;

/// What the human is asked to do, in words; also the card's `data-need`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    ApprovePlan,
    /// The holder of a claimed task proposed new acceptance specs for its approved plan.
    ApproveSpecChange,
    BlockedOnYou,
    Review,
    Reply,
    WorkRequest,
    /// A delivering task's PR fails CI.
    CiFailing,
    /// A delivering task's PR was closed without merging.
    PrClosedUnmerged,
    /// A delivering task's PR was merged into a branch other than the default.
    MergedElsewhere,
    /// A PR has conflicted with its base for its grace period (`escalate_after`).
    PrConflict,
    /// Two open PRs have changed the same files for their grace period (`escalate_after`).
    PrOverlap,
    /// An open PR reached its project's `review.max_rounds`.
    ReviewCap,
    /// A linked PR has been removed from its merge queue at least twice on the current head.
    RepeatedDequeue,
    /// A stack's bottom PRs are ready and auto-merge won't take them (off, shadow, paused,
    /// high risk, a release PR): one card per stack, with Merge
    /// (`service::delivery::owner_merge`).
    ReadyToMerge,
    /// A review round is due on an open PR and Axle has no write token to request it.
    ReviewRound,
    /// Autonomy nudged the holder `work.autonomy_max_nudges` times without progress. The
    /// built-in policy keeps nudging (the task is only flagged); a task a custom policy or an
    /// older release blocked on the human shows here instead of "Blocked on you".
    NoProgress,
    /// Agents claimed and released the task `work.fruitless_release_limit` times with no
    /// work between, so Axle moved it to the backlog (its newest `backlogged` event has the
    /// reason `fruitless`). Start, Cancel or reply.
    KeepsReleasing,
    /// A follow-up subtask on a PR no agent has claimed for `work.followup_owner_grace`.
    PrFixer,
    /// A session stayed busy without tool activity past its autonomy threshold.
    BusySilence,
    /// A delegation or claimed task with no activity for `work.stall_minutes`.
    Stalled,
    /// A blocked task not waiting on the human, or a review or delivering task whose PR
    /// conflicts or fails CI, whose holder's agent made no tool call for its grace period
    /// (`service::stalls::holders_among`), with what `work.stall_release_hours` will do.
    StaleHolder,
    /// A session handoff is saved and the human types `/clear` (no pane driver).
    HandoffReady,
    /// A handoff was loaded into a fresh session no continue prompt reached.
    HandoffLoaded,
    /// A plugin contains executable parts whose first install needs owner approval.
    SourceInstall,
    /// A source's new commit waits for review, or its repository moved (`source_update`).
    SourceUpdate,
    /// A source with the auto policy took an update without review; keep or revert it.
    SourceAutoUpdated,
    /// A machine reports an installed plugin at a commit the owner did not approve
    /// (`service::plugin_asks::check_commit`).
    PluginCommit,
    /// The GitHub App lacks a permission, event or webhook setting Axle asks for, or an
    /// installation has not accepted one (`service::github_app_sync`).
    GithubApp,
    /// Open tasks in a project that picks up which a hold keeps from every agent (usage
    /// cap, no live session, build cap, quiet hours), with Wake now.
    WaitingOnAgents,
    /// A fleet run failed, timed out, or was lost after its last retry, and nothing has
    /// run the task since (`ui::fleet`), with Retry.
    RunFailed,
    /// A fleet run queued past its project's `fleet.unclaimed_alert_minutes`, with why.
    RunUnclaimed,
    /// A node offers a harness that needs signing in on that machine.
    NodeNeedsLogin,
    /// A node is offline while runs wait.
    NodeOffline,
    /// A config file changes a gated setting (or the lock list); the value in force stays
    /// until the owner approves (`service::config_files`).
    ConfigChange,
    /// A config file's newest version was refused; the last good one stays in force.
    ConfigRefused,
    /// An approved event sink was switched off after repeated failed deliveries
    /// (`service::event_sinks`); "Approve again" on the Registry tab resumes it.
    SinkStopped,
    /// A project with Released on has merged tasks waiting for a release it never records
    /// (`service::delivery::stuck::no_release_projects`): one card per project.
    NoReleases,
}

impl Need {
    /// Its class: what the human decides, or an agent-side problem (see `escalate_after`).
    pub fn class(&self) -> Class {
        match self {
            Need::ApprovePlan
            | Need::ApproveSpecChange
            | Need::WorkRequest
            | Need::BlockedOnYou
            | Need::NoProgress
            | Need::KeepsReleasing
            | Need::Reply
            | Need::HandoffReady
            | Need::HandoffLoaded
            | Need::SourceInstall
            | Need::SourceUpdate
            | Need::SourceAutoUpdated
            | Need::PluginCommit
            | Need::GithubApp
            | Need::WaitingOnAgents
            | Need::ReviewCap
            | Need::RepeatedDequeue
            | Need::ReadyToMerge
            | Need::ReviewRound
            | Need::NodeNeedsLogin
            | Need::ConfigChange
            | Need::ConfigRefused
            | Need::SinkStopped
            | Need::NoReleases => Class::Decision,
            Need::CiFailing
            | Need::PrClosedUnmerged
            | Need::MergedElsewhere
            | Need::PrConflict
            | Need::PrOverlap
            | Need::PrFixer
            | Need::BusySilence
            | Need::Stalled
            | Need::StaleHolder
            | Need::Review
            | Need::RunFailed
            | Need::RunUnclaimed
            | Need::NodeOffline => Class::Problem,
        }
    }

    pub fn key(&self) -> &'static str {
        match self {
            Need::ApprovePlan => "plan",
            Need::ApproveSpecChange => "spec-change",
            Need::BlockedOnYou => "blocked",
            Need::Review => "review",
            Need::Reply => "reply",
            Need::WorkRequest => "request",
            Need::CiFailing => "ci-failing",
            Need::PrClosedUnmerged => "pr-closed",
            Need::MergedElsewhere => "merged-elsewhere",
            Need::PrConflict => "pr-conflict",
            Need::PrOverlap => "pr-overlap",
            Need::ReviewCap => "review-cap",
            Need::RepeatedDequeue => "repeated-dequeue",
            Need::ReadyToMerge => "ready-to-merge",
            Need::ReviewRound => "review-round",
            Need::NoProgress => "no-progress",
            Need::KeepsReleasing => "keeps-releasing",
            Need::PrFixer => "pr-fixer",
            Need::BusySilence => "busy-silence",
            Need::Stalled => "stalled",
            Need::StaleHolder => "stale-holder",
            Need::HandoffReady => "handoff-ready",
            Need::HandoffLoaded => "handoff-loaded",
            Need::SourceInstall => "source-install",
            Need::SourceUpdate => "source-update",
            Need::SourceAutoUpdated => "source-auto-updated",
            Need::PluginCommit => "plugin-commit",
            Need::GithubApp => "github-app",
            Need::WaitingOnAgents => "waiting-on-agents",
            Need::RunFailed => "run-failed",
            Need::RunUnclaimed => "run-unclaimed",
            Need::NodeNeedsLogin => "node-login",
            Need::NodeOffline => "node-offline",
            Need::ConfigChange => "config-change",
            Need::ConfigRefused => "config-refused",
            Need::SinkStopped => "sink-stopped",
            Need::NoReleases => "no-releases",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Need::ApprovePlan => "Approve plan",
            Need::ApproveSpecChange => "Approve spec change",
            Need::BlockedOnYou => "Blocked on you",
            Need::Review => "Review",
            Need::Reply => "Reply",
            Need::WorkRequest => "Work request",
            Need::CiFailing => "CI failing",
            Need::PrClosedUnmerged => "PR closed unmerged",
            Need::MergedElsewhere => "Merged elsewhere",
            Need::PrConflict => "PR conflict",
            Need::PrOverlap => "PR overlap",
            Need::ReviewCap => "Review cap reached",
            Need::RepeatedDequeue => "Repeated queue removals",
            Need::ReadyToMerge => "Ready to merge",
            Need::ReviewRound => "Review round needed",
            Need::NoProgress => "No progress",
            Need::KeepsReleasing => "Keeps being released",
            Need::PrFixer => "PR needs a fixer",
            Need::BusySilence => "Busy without activity",
            Need::Stalled => "Stalled",
            Need::StaleHolder => "Stale holder",
            Need::HandoffReady => "Handoff ready",
            Need::HandoffLoaded => "Handoff loaded",
            Need::SourceInstall => "Approve plugin install",
            Need::SourceUpdate => "Review source update",
            Need::SourceAutoUpdated => "Changed without review",
            Need::PluginCommit => "Installed commit not approved",
            Need::GithubApp => "GitHub App settings",
            Need::WaitingOnAgents => "Waiting on agents",
            Need::RunFailed => "Fleet run failed",
            Need::RunUnclaimed => "Fleet run waiting",
            Need::NodeNeedsLogin => "Node needs sign-in",
            Need::NodeOffline => "Node offline",
            Need::ConfigChange => "Config change",
            Need::ConfigRefused => "Config file refused",
            Need::SinkStopped => "Event sink stopped",
            Need::NoReleases => "No releases",
        }
    }

    /// `n` cards of this kind, in words, for the strip's summary line: `1 plan`,
    /// `2 work requests`, `2 CI failing`.
    pub fn count_label(&self, n: usize) -> String {
        let (one, many) = match self {
            Need::ApprovePlan => ("plan", "plans"),
            Need::ApproveSpecChange => ("spec change", "spec changes"),
            Need::BlockedOnYou => ("blocked on you", "blocked on you"),
            Need::Review => ("review", "reviews"),
            Need::Reply => ("reply", "replies"),
            Need::WorkRequest => ("work request", "work requests"),
            Need::CiFailing => ("CI failing", "CI failing"),
            Need::PrClosedUnmerged => ("PR closed unmerged", "PRs closed unmerged"),
            Need::MergedElsewhere => ("merged elsewhere", "merged elsewhere"),
            Need::PrConflict => ("PR conflict", "PR conflicts"),
            Need::PrOverlap => ("PR overlap", "PR overlaps"),
            Need::ReviewCap => ("review cap reached", "review caps reached"),
            Need::RepeatedDequeue => ("repeated queue removal", "repeated queue removals"),
            Need::ReadyToMerge => ("ready to merge", "ready to merge"),
            Need::ReviewRound => ("review round needed", "review rounds needed"),
            Need::NoProgress => ("no progress", "no progress"),
            Need::KeepsReleasing => ("keeps being released", "keep being released"),
            Need::PrFixer => ("PR needs a fixer", "PRs need a fixer"),
            Need::BusySilence => ("busy without activity", "busy without activity"),
            Need::Stalled => ("stalled", "stalled"),
            Need::StaleHolder => ("stale holder", "stale holders"),
            Need::HandoffReady => ("handoff ready", "handoffs ready"),
            Need::HandoffLoaded => ("handoff loaded", "handoffs loaded"),
            Need::SourceInstall => ("plugin install approval", "plugin install approvals"),
            Need::SourceUpdate => ("source update", "source updates"),
            Need::SourceAutoUpdated => (
                "source changed without review",
                "sources changed without review",
            ),
            Need::PluginCommit => (
                "installed commit not approved",
                "installed commits not approved",
            ),
            Need::GithubApp => ("GitHub App settings", "GitHub App settings"),
            Need::WaitingOnAgents => ("waiting on agents", "waiting on agents"),
            Need::RunFailed => ("fleet run failed", "fleet runs failed"),
            Need::RunUnclaimed => ("fleet run waiting", "fleet runs waiting"),
            Need::NodeNeedsLogin => ("node needs sign-in", "node sign-ins needed"),
            Need::NodeOffline => ("node offline", "nodes offline"),
            Need::ConfigChange => ("config change", "config changes"),
            Need::ConfigRefused => ("config file refused", "config files refused"),
            Need::SinkStopped => ("event sink stopped", "event sinks stopped"),
            Need::NoReleases => ("project with no releases", "projects with no releases"),
        };
        format!("{n} {}", if n == 1 { one } else { many })
    }
}

/// The cards in the order the strip and the page show them: kind by kind, each kind where
/// its first card was, the cards of a kind in their own order.
pub struct Needs {
    /// The cards shown: neither snoozed nor dismissed. Every count is theirs.
    pub cards: Vec<NeedCard>,
    pub groups: Vec<NeedGroup>,
    /// Snoozed cards, the soonest back first.
    pub snoozed: Vec<Hidden>,
    /// Dismissed cards, the latest dismissed first.
    pub dismissed: Vec<Hidden>,
}

/// A snoozed or dismissed card, listed on the Needs you page.
pub struct Hidden {
    pub card: NeedCard,
    /// When a snooze ends, in the server's local time (`2026-12-05 09:00`), and as RFC 3339.
    pub until: Option<(String, String)>,
    at: OffsetDateTime,
}

/// The snooze presets: the form value and its words.
pub const SNOOZES: [(&str, &str); 4] = [
    ("1h", "1 hour"),
    ("4h", "4 hours"),
    ("tomorrow", "Tomorrow 09:00"),
    ("1w", "1 week"),
];

/// When a snooze preset ends, from `now`; `None` for an unknown one. "tomorrow" is 09:00 on
/// the next day in the server's local time zone (UTC when it has none).
pub fn snooze_until(clock: &dyn crate::clock::Clock, preset: &str) -> Option<OffsetDateTime> {
    let now = clock.now();
    match preset {
        "1h" => Some(now + Duration::hours(1)),
        "4h" => Some(now + Duration::hours(4)),
        "1w" => Some(now + Duration::weeks(1)),
        "tomorrow" => {
            let local = now.to_offset(clock.local_offset(now));
            let day = local.date().next_day()?;
            let nine = time::PrimitiveDateTime::new(day, time::Time::from_hms(9, 0, 0).ok()?);
            // The offset that applies at 09:00 that day (daylight saving may differ from now).
            let guess = nine.assume_offset(local.offset());
            Some(
                nine.assume_offset(clock.local_offset(guess))
                    .to_offset(time::UtcOffset::UTC),
            )
        }
        _ => None,
    }
}

/// `at` in the server's local time, to the minute: `2026-12-05 09:00`.
pub fn local_minute(clock: &dyn crate::clock::Clock, at: OffsetDateTime) -> String {
    let t = at.to_offset(clock.local_offset(at));
    format!("{} {:02}:{:02}", t.date(), t.hour(), t.minute())
}

/// Whether `hide` (still live) applies to `card`: its fingerprint is the card's, or, for a
/// stall dismissed before Needs you had hides (`before:<time>`), the work has had no activity
/// since.
fn hides(hide: &crate::store::NeedsYouHide, card: &NeedCard) -> bool {
    if hide.fingerprint == card.fingerprint {
        return true;
    }
    let before = hide
        .fingerprint
        .strip_prefix("before:")
        .and_then(|t| OffsetDateTime::parse(t, &Rfc3339).ok());
    let since = OffsetDateTime::parse(&card.since, &Rfc3339).ok();
    card.need == Need::Stalled && matches!((before, since), (Some(b), Some(s)) if s <= b)
}

/// Needs you without the cards' content: each shown and hidden card's key and fingerprint.
/// Kept with the top bar's shared counts (`transport::Snapshot`), so an action can answer
/// with the count it leaves without building the cards again, and the pushed counts can tell
/// whether anything changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NeedsCount {
    pub shown: Vec<(String, String)>,
    pub hidden: Vec<(String, String)>,
}

impl NeedsCount {
    /// The top bar's "N need you".
    pub fn len(&self) -> usize {
        self.shown.len()
    }

    pub fn is_empty(&self) -> bool {
        self.shown.is_empty()
    }
}

/// One kind's run of cards in `Needs::cards`.
pub struct NeedGroup {
    pub need: Need,
    /// How many cards come before this group (its first card is `need-{first + 1}`).
    pub first: usize,
    pub len: usize,
}

impl Needs {
    /// Every card, split into shown, snoozed and dismissed by the human's hides. A hide that
    /// no longer hides anything (its card is gone, its situation changed or its snooze ended)
    /// is pruned here, on read. The hides are read before the cards are built, and only
    /// hides made before this read began are pruned, so a hide set while the cards were being
    /// built (perhaps for a situation newer than this snapshot) is never lost.
    pub(super) async fn load(state: &AppState, labels: &mut Labels<'_>) -> StoreResult<Self> {
        let now = state.clock.now();
        let rows = state.store.needs_you_hides().await?;
        let cards = needs_you(state, labels).await?;
        let by_key: std::collections::HashMap<&str, &crate::store::NeedsYouHide> =
            rows.iter().map(|h| (h.card_key.as_str(), h)).collect();
        let mut used = std::collections::HashSet::new();
        let (mut shown, mut snoozed, mut dismissed) = (Vec::new(), Vec::new(), Vec::new());
        for card in cards {
            match by_key.get(card.key.as_str()) {
                Some(h) if h.live_at(now) && hides(h, &card) => {
                    used.insert(h.card_key.clone());
                    let hidden = Hidden {
                        until: h.until.map(|u| {
                            (
                                local_minute(&*state.clock, u),
                                u.format(&Rfc3339).unwrap_or_default(),
                            )
                        }),
                        at: h.until.unwrap_or(h.created_at),
                        card,
                    };
                    if h.until.is_some() {
                        snoozed.push(hidden);
                    } else {
                        dismissed.push(hidden);
                    }
                }
                _ => shown.push(card),
            }
        }
        let stale: Vec<_> = rows
            .iter()
            .filter(|h| !used.contains(&h.card_key) && h.created_at < now)
            .cloned()
            .collect();
        if !stale.is_empty() {
            state.store.prune_needs_you_hides(&stale).await?;
        }
        snoozed.sort_by_key(|h| h.at);
        dismissed.sort_by_key(|h| std::cmp::Reverse(h.at));
        let mut needs = Self::new(shown);
        needs.snoozed = snoozed;
        needs.dismissed = dismissed;
        Ok(needs)
    }

    /// Each card's key and fingerprint, shown and hidden: all the counts need, and what
    /// tells whether the cards changed (`NeedsCount`).
    pub fn count(&self) -> NeedsCount {
        let mark = |c: &NeedCard| (c.key.clone(), c.fingerprint.clone());
        NeedsCount {
            shown: self.cards.iter().map(mark).collect(),
            hidden: self
                .snoozed
                .iter()
                .chain(&self.dismissed)
                .map(|h| mark(&h.card))
                .collect(),
        }
    }

    /// Snoozed and dismissed cards: the strip's "(N snoozed)".
    pub fn hidden_len(&self) -> usize {
        self.snoozed.len() + self.dismissed.len()
    }

    pub fn new(mut cards: Vec<NeedCard>) -> Self {
        let mut kinds: Vec<Need> = Vec::new();
        for c in &cards {
            if !kinds.contains(&c.need) {
                kinds.push(c.need);
            }
        }
        // A stable sort keeps each kind's cards in their order.
        cards.sort_by_key(|c| kinds.iter().position(|k| *k == c.need));
        let mut groups = Vec::with_capacity(kinds.len());
        let mut first = 0;
        for need in kinds {
            let len = cards.iter().filter(|c| c.need == need).count();
            groups.push(NeedGroup { need, first, len });
            first += len;
        }
        Needs {
            cards,
            groups,
            snoozed: Vec::new(),
            dismissed: Vec::new(),
        }
    }

    /// Only the cards about project `key`, and those about no project (a message to you).
    pub fn in_project(self, key: &str) -> Self {
        let keep = |c: &NeedCard| c.project.as_ref().is_none_or(|p| p.key == key);
        let mut scoped = Needs::new(self.cards.into_iter().filter(|c| keep(c)).collect());
        scoped.snoozed = self.snoozed.into_iter().filter(|h| keep(&h.card)).collect();
        scoped.dismissed = self
            .dismissed
            .into_iter()
            .filter(|h| keep(&h.card))
            .collect();
        scoped
    }

    pub fn len(&self) -> usize {
        self.cards.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cards.is_empty()
    }

    /// The strip's counts by kind, in card order: `["1 plan", "2 CI failing"]`.
    pub fn summary(&self) -> Vec<String> {
        self.groups
            .iter()
            .map(|g| g.need.count_label(g.len))
            .collect()
    }

    /// The cards of one group.
    pub fn group_cards(&self, g: &NeedGroup) -> &[NeedCard] {
        &self.cards[g.first..g.first + g.len]
    }
}

pub struct NeedCard {
    pub need: Need,
    /// This card's class: its kind's (`Need::class`), except a review of a task the human
    /// created, which is a Decision.
    pub class: Class,
    /// The signal aspect drawn beside the label.
    pub aspect: &'static str,
    /// The thing it is about: the task's title, else the message's subject.
    pub title: String,
    /// Where the title links.
    pub href: String,
    pub project: Option<ProjectLabel>,
    /// The agent that is waiting (plan author, reviewer-to-be, sender).
    pub agent: Option<String>,
    /// For a message in a thread, the task it belongs to.
    pub task_title: Option<String>,
    pub preview: Option<String>,
    /// For plan cards: the plan rendered from markdown (safe HTML), shown clipped.
    pub plan_html: Option<String>,
    /// For plan cards: the task was sent from the backlog for a plan only, so approving
    /// returns it there.
    pub plan_only: bool,
    /// For plan cards: the model it was written on, in words (`plan_model_words`).
    pub plan_model: Option<String>,
    /// For plan cards: the plan's acceptance specs (agent-written).
    pub plan_specs: Vec<crate::service::specs::Spec>,
    /// For reprioritize plan cards: what approving would apply, read live.
    pub plan_order: Option<crate::service::rank::Preview>,
    /// How long it has waited, e.g. `12m`.
    pub waited: String,
    pub since: String,
    /// For plan cards: the task to decide on and the plan shown (sent with the decision).
    pub task_id: Option<String>,
    pub plan_id: Option<String>,
    /// For plan cards: its automatic approval (countdown and Stop, or why it is manual).
    pub plan_auto: Option<super::plan_auto::AutoChip>,
    /// For reply cards: the message, which can be dismissed.
    pub message_id: Option<String>,
    pub importance: &'static str,
    /// For reply cards whose sender offered quick replies: the answers (peer text) and where
    /// a reply goes.
    pub options: Vec<String>,
    pub reply: Option<ReplyTarget>,
    /// For "Blocked on you" cards: the task whose thread the reply box posts to; for "PR
    /// closed unmerged" cards whose every PR closed: the task Complete anyway, Back to open
    /// and Cancel act on.
    pub reply_task: Option<String>,
    /// For work-request cards: the line `Work request · <project> ← <agent> · <age>`, and the
    /// version the decision applies to.
    pub request_head: Option<String>,
    pub request_version: Option<i64>,
    /// For review-cap cards: the PR.
    pub pr_url: Option<String>,
    /// For stalled and stale-holder cards: what the actions act on.
    pub stall: Option<StallCard>,
    /// For cards about a held task: whether Axle will release it on its own, in words
    /// ("Auto-releases in 5 h", "Waits on you: never auto-released").
    pub stall_line: Option<String>,
    /// For cards with a Release action: where the task's unpushed work is (`host:path`), when
    /// releasing it would leave that work behind (`stalls::unpushed_workspace`).
    pub lost_work: Option<String>,
    /// For handoff-ready cards: the handoff Cancel acts on.
    pub handoff_id: Option<String>,
    /// For GitHub App cards: what to change, grouped by where (`ui::github_app`).
    pub app_checklist: Option<super::github_app::AppChecklist>,
    /// For config change and config file refused cards: the change or the refusal.
    pub config: Option<ConfigCard>,
    /// For cards about a task: its priority (a chip unless normal; orders cards of one kind).
    pub priority: Option<Priority>,
    /// For No progress cards: the project whose autonomy the card can turn off; for
    /// Waiting on agents, the project Wake now offers; for No releases, the project whose
    /// Released stage Turn off Released switches off.
    pub autonomy_project: Option<String>,
    /// For Decision cards about a task: the titles of blocked tasks that wait on it (folded
    /// into this card, see `fold_waiting`).
    pub also_unblocks: Vec<String>,
    /// For Decision cards: the task the decision is about.
    pub subject: Option<TaskId>,
    /// `kind:subject`: what a snooze or dismissal is stored under (`needs_you_hides`).
    pub key: String,
    /// A short hash of what defines the card's situation (see `fingerprint`): a hide applies
    /// only while it is unchanged.
    pub fingerprint: String,
    /// The task the card is about, whose history records a hide and its undoing.
    pub about: Option<TaskId>,
    /// A structured question attached to a human-waiting task.
    pub question: Option<HumanQuestion>,
    /// For ready-to-merge cards: the stack, its ready run and Merge's state.
    pub merge: Option<crate::service::delivery::owner_merge::MergeStatus>,
    /// For spec change cards: the pending change, spec by spec.
    pub spec_change: Option<SpecChangeView>,
}

/// A pending spec change, ready to show: what Approve or Reject applies to, the holder's
/// reason (agent-written) and each spec it touches.
pub struct SpecChangeView {
    /// The `spec_change_proposed` event's id, sent with the decision.
    pub proposal: String,
    pub at: OffsetDateTime,
    pub reason: String,
    pub lines: Vec<SpecChangeLine>,
}

/// One spec a change touches. `kind` is `run` (its check command changes), `text` (only its
/// Given/When/Then), `added` or `removed`; the runs are blank where there is none.
pub struct SpecChangeLine {
    pub name: String,
    pub kind: &'static str,
    pub old_run: String,
    pub new_run: String,
    /// The Given/When/Then the owner approves: each changed field of a changed spec, every
    /// field of an added one (`before` blank).
    pub wording: Vec<SpecWording>,
}

/// One Given/When/Then field of a spec change, before and after (agent-written).
pub struct SpecWording {
    pub field: &'static str,
    pub before: String,
    pub after: String,
}

/// The task's pending spec change against its approved specs, from its history (oldest
/// first); `None` when nothing waits.
pub fn spec_change_view(events: &[TaskEvent]) -> Option<SpecChangeView> {
    use crate::service::specs;
    let pending = specs::pending_change(events)?;
    let approved = specs::approved(events).map(specs::of).unwrap_or_default();
    let lines = specs::diff(&approved, &specs::of(pending))
        .into_iter()
        .map(|c| {
            let run =
                |s: &Option<specs::Spec>| s.as_ref().map(|s| s.run.clone()).unwrap_or_default();
            let kind = match (&c.old, &c.new) {
                (Some(o), Some(n)) if o.run != n.run => "run",
                (Some(_), Some(_)) => "text",
                (None, _) => "added",
                (_, None) => "removed",
            };
            let wording = match (&c.old, &c.new) {
                (old, Some(n)) => [
                    ("Given", old.as_ref().map(|o| &o.given), &n.given),
                    ("When", old.as_ref().map(|o| &o.when), &n.when),
                    ("Then", old.as_ref().map(|o| &o.then), &n.then),
                ]
                .into_iter()
                .filter(|(_, before, after)| *before != Some(*after))
                .map(|(field, before, after)| SpecWording {
                    field,
                    before: before.cloned().unwrap_or_default(),
                    after: after.clone(),
                })
                .collect(),
                (_, None) => Vec::new(),
            };
            SpecChangeLine {
                kind,
                old_run: run(&c.old),
                new_run: run(&c.new),
                name: c.name,
                wording,
            }
        })
        .collect();
    Some(SpecChangeView {
        proposal: pending.id.to_string(),
        at: pending.at,
        reason: specs::reason_of(pending),
        lines,
    })
}

pub struct HumanQuestion {
    pub ask: String,
    pub options: Vec<String>,
    pub revision: i64,
    /// Deadline after which the card is marked stale; age never resolves it.
    pub stale_at: Option<String>,
    pub stale: bool,
}

impl NeedCard {
    /// The priority chip's value and words (`high`, `high priority`); `None` for normal and
    /// for cards not about a task.
    pub fn priority_chip(&self) -> Option<(&'static str, &'static str)> {
        let p = self.priority?;
        Some((p.as_str(), p.label()?))
    }

    /// What Release does, for its confirm dialog, with a warning when the work is not pushed.
    pub fn release_consequence(&self) -> String {
        let base = "Its agent loses the claim and the task reopens, so another agent can claim it.";
        match &self.lost_work {
            Some(at) => format!("{base} {}", lost_work_warning(at)),
            None => base.to_string(),
        }
    }

    /// The priority chip's `data-chip` (`priority-high`).
    pub fn priority_kind(&self) -> String {
        self.priority_chip()
            .map(|(k, _)| format!("priority-{k}"))
            .unwrap_or_default()
    }
}

/// What a config card shows (`config_needs`).
pub enum ConfigCard {
    /// A change waiting for Approve or Reject, and the key it changes (`lock`: the lock list).
    Change(super::settings::PendingRow, String),
    Refused(super::settings::FileError),
    /// A plugin install card's contents list (and, for an update, what changed first).
    Plugin(PluginContents),
}

/// What a plugin install card lists: everything the plugin runs at that commit, each with
/// its file, and for an update the entries added and removed since the live commit.
pub struct PluginContents {
    pub entries: Vec<PluginEntry>,
    /// The live commit an update is compared with; `None` for a first install.
    pub changes_from: Option<String>,
    pub added: Vec<PluginEntry>,
    pub removed: Vec<PluginEntry>,
}

/// One contents-list row, peer text from the plugin's repository.
pub struct PluginEntry {
    pub kind: &'static str,
    pub name: String,
    pub detail: String,
    pub path: String,
    pub url: Option<String>,
}

impl PluginContents {
    fn from_value(value: &serde_json::Value) -> Self {
        use crate::service::sources::layout::ContentEntry;
        let list = |v: Option<&serde_json::Value>| -> Vec<PluginEntry> {
            v.and_then(|v| serde_json::from_value::<Vec<ContentEntry>>(v.clone()).ok())
                .unwrap_or_default()
                .into_iter()
                .map(|e| PluginEntry {
                    kind: match e.kind.as_str() {
                        "hook" => "Hook",
                        "mcp_server" => "MCP server",
                        "lsp_server" => "LSP server",
                        "bin" => "Binary",
                        "monitor" => "Monitor",
                        "mod" => "Mod",
                        "agent" => "Agent",
                        "plugin_dependency" => "Dependency plugin",
                        "npm_package" => "npm package",
                        "headers_helper" => "Headers helper",
                        "command_source" => "Command source",
                        _ => "Other",
                    },
                    url: e.url(),
                    name: peer_line(&e.name, TITLE_CUT),
                    detail: peer_line(&e.detail, PREVIEW),
                    path: e.path,
                })
                .collect()
        };
        let changes = value.get("changes").filter(|c| !c.is_null());
        PluginContents {
            entries: list(value.get("inventory")),
            changes_from: changes
                .and_then(|c| c.get("from"))
                .and_then(|f| f.as_str())
                .map(str::to_owned),
            added: list(changes.and_then(|c| c.get("added"))),
            removed: list(changes.and_then(|c| c.get("removed"))),
        }
    }
}

impl NeedCard {
    /// For a config change card: the change and its key.
    pub fn config_change(&self) -> Option<(&super::settings::PendingRow, &str)> {
        match &self.config {
            Some(ConfigCard::Change(r, key)) => Some((r, key)),
            _ => None,
        }
    }

    /// For a config file refused card: the refusal.
    pub fn config_refused(&self) -> Option<&super::settings::FileError> {
        match &self.config {
            Some(ConfigCard::Refused(e)) => Some(e),
            _ => None,
        }
    }

    /// For a plugin install card: its contents list.
    pub fn plugin_contents(&self) -> Option<&PluginContents> {
        match &self.config {
            Some(ConfigCard::Plugin(c)) => Some(c),
            _ => None,
        }
    }
}

/// The release warning when a task's work is only in `at` (`host:path`): no push, no PR.
pub fn lost_work_warning(at: &str) -> String {
    format!(
        "Its work is not pushed and has no open PR: it stays only in {at}, and the next agent \
         starts without it."
    )
}

/// The target of a "Stalled" card's actions.
pub struct StallCard {
    /// `task` or `delegation`: the path segment of the actions.
    pub kind: &'static str,
    pub id: String,
    /// Re-dispatch is offered for delegations only (a task has no brief to dispatch).
    pub can_redispatch: bool,
}

/// Characters of a request's title shown on its card.
const TITLE_CUT: usize = 80;

/// Peer-written text for a card: its frame markers defused, control and bidirectional
/// characters dropped, folded to one line and cut at `max` characters.
pub(super) fn peer_line(text: &str, max: usize) -> String {
    let clean: String = crate::mcp::defuse(text)
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| {
            !c.is_control() && !matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect();
    let flat = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(max) {
        Some((cut, _)) => format!("{}…", &flat[..cut]),
        None => flat,
    }
}

/// A card's fingerprint: a short hash of the fields that define its situation, per kind:
///
/// - Approve plan: the plan message; Reply: the message; Work request: the task version;
/// - Blocked on you / No progress: the reason (nudges) and since;
/// - CI failing: the head SHA and the failing checks;
/// - PR closed, merged elsewhere, conflict: the PR number and head SHA (overlap: both PRs');
/// - Stalled: the last activity; Review: when it entered review;
/// - Review cap: the PR number and rounds; handoffs: the handoff;
/// - PR needs a fixer: the follow-up subtask (folded into a PR's card, it joins that card's).
pub fn fingerprint(parts: &[&str]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update([0u8]);
    }
    h.finalize()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A PR's fingerprint: its number and head.
fn pr_fp(pr: &crate::domain::TaskPr) -> String {
    fingerprint(&[
        &pr.number.unwrap_or_default().to_string(),
        pr.head_sha.as_deref().unwrap_or_default(),
    ])
}

/// "42s", "12m", "3h", "2d".
pub fn waited(now: OffsetDateTime, since: OffsetDateTime) -> String {
    let secs = (now - since).whole_seconds().max(0);
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

fn clip(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(PREVIEW) {
        Some((cut, _)) => format!("{}…", &flat[..cut]),
        None => flat,
    }
}

/// "Planned on <model>" when `event` (the task's newest `plan_submitted`) recorded the model
/// `plan` was written on, else "Model not reported". Only a flag: a plan without one is
/// still decided as any other.
pub fn plan_model_words(event: Option<&TaskEvent>, plan: &Message) -> String {
    event
        .and_then(|e| e.payload.as_ref())
        .filter(|p| p["plan"].as_str() == Some(plan.id.to_string().as_str()))
        .and_then(|p| p["model"].as_str())
        .map_or("Model not reported".into(), |m| format!("Planned on {m}"))
}

/// The latest `plan` message in a task's thread.
pub async fn latest_plan(state: &AppState, task: TaskId) -> StoreResult<Option<Message>> {
    Ok(state
        .store
        .task_thread(task)
        .await?
        .into_iter()
        .rev()
        .find(|m| m.kind == MessageKind::Plan))
}

/// Where cards come from: one builder each. Checking one card (`card_by_key`) runs only
/// the builder its kind comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Requests,
    Plans,
    SpecChanges,
    Blocked,
    PlanningStops,
    KeepsReleasing,
    Reviews,
    Delivery,
    Releases,
    Conflict,
    Overlap,
    ReviewCap,
    RepeatedDequeue,
    ReadyToMerge,
    Fixers,
    BusySilence,
    Stalled,
    StaleHolders,
    Handoffs,
    GithubApp,
    WaitingOnAgents,
    Fleet,
    Config,
    Installs,
    Replies,
}

const EVERY_SOURCE: [Source; 25] = [
    Source::Requests,
    Source::Plans,
    Source::SpecChanges,
    Source::Blocked,
    Source::PlanningStops,
    Source::KeepsReleasing,
    Source::Reviews,
    Source::Delivery,
    Source::Releases,
    Source::Conflict,
    Source::Overlap,
    Source::ReviewCap,
    Source::RepeatedDequeue,
    Source::ReadyToMerge,
    Source::Fixers,
    Source::BusySilence,
    Source::Stalled,
    Source::StaleHolders,
    Source::Handoffs,
    Source::GithubApp,
    Source::WaitingOnAgents,
    Source::Fleet,
    Source::Config,
    Source::Installs,
    Source::Replies,
];

/// The cards Needs you shows now (neither snoozed nor dismissed), in its order: what
/// `GET /v1/operator/needs` lists.
pub(crate) async fn shown(state: &AppState) -> StoreResult<Vec<NeedCard>> {
    let mut labels = Labels::load(&*state.store).await?;
    Ok(Needs::load(state, &mut labels).await?.cards)
}

/// Every card, plans first, then tasks blocked on the human, then reviews, then messages;
/// each group highest priority first, then oldest.
pub(super) async fn needs_you(
    state: &AppState,
    labels: &mut Labels<'_>,
) -> StoreResult<Vec<NeedCard>> {
    cards_from(state, labels, &EVERY_SOURCE).await
}

/// The card stored under `key` (`kind:subject`) as it is now, built from its own builder
/// and only the tasks it names: what Snooze and Dismiss check a card's fingerprint against,
/// without building every other card. `None`: no such card (any more).
///
/// A reply card is the message itself (its fingerprint is the message id): it is checked
/// with one read of the message, not the human's whole attention list. A hide for a reply
/// that has meanwhile been archived hides nothing and is pruned on the next full read.
pub(super) async fn card_by_key(state: &AppState, key: &str) -> StoreResult<Option<NeedCard>> {
    let (kind, subject) = key.split_once(':').unwrap_or((key, ""));
    if kind == "source_install"
        || kind == crate::service::sources::updates::KIND
        || kind == crate::service::plugin_asks::COMMIT_KIND
    {
        return Ok(source_install_needs(
            state.store.open_pending_changes().await?,
            state.clock.now(),
            Some(subject),
        )
        .into_iter()
        .find(|c| c.key == key));
    }
    // A stack spans tasks the key does not name: built with every task, then found.
    if kind == Need::ReadyToMerge.key() {
        let mut labels = Labels::load(&*state.store).await?;
        return Ok(ready_to_merge_needs(state, &mut labels, state.clock.now())
            .await?
            .into_iter()
            .find(|c| c.key == key));
    }
    let ids = |s: &str| -> Vec<TaskId> { s.split(':').filter_map(|p| p.parse().ok()).collect() };
    let (from, tasks): (&[Source], Vec<TaskId>) = match kind {
        "request" => (&[Source::Requests], ids(subject)),
        "plan" => (&[Source::Plans], ids(subject)),
        "spec-change" => (&[Source::SpecChanges], ids(subject)),
        "blocked" => (&[Source::Blocked], ids(subject)),
        "no-progress" => (&[Source::Blocked, Source::PlanningStops], ids(subject)),
        "keeps-releasing" => (&[Source::KeepsReleasing], ids(subject)),
        "review" => (&[Source::Reviews], ids(subject)),
        // With the stale holder a CI failing or conflict card may carry (its fingerprint).
        // Both PR kinds: the holder folds into the first of them, as in the full read.
        "ci-failing" | "pr-conflict" => (
            &[Source::Delivery, Source::Conflict, Source::StaleHolders],
            ids(subject),
        ),
        "pr-closed" | "merged-elsewhere" => (&[Source::Delivery], ids(subject)),
        "no-releases" => (&[Source::Releases], Vec::new()),
        "pr-overlap" => (&[Source::Overlap], ids(subject)),
        "review-cap" | "review-round" => (&[Source::ReviewCap], ids(subject)),
        "repeated-dequeue" => (
            &[Source::RepeatedDequeue],
            subject
                .split_once(':')
                .and_then(|(id, _)| id.parse().ok())
                .into_iter()
                .collect(),
        ),
        "pr-fixer" => (&[Source::Fixers], ids(subject)),
        "busy-silence" => (&[Source::BusySilence], ids(subject)),
        "stalled" => (
            &[Source::Stalled],
            match subject.split_once(':') {
                Some(("task", id)) => ids(id),
                _ => Vec::new(),
            },
        ),
        "stale-holder" => (&[Source::StaleHolders], ids(subject)),
        "handoff-ready" | "handoff-loaded" => (&[Source::Handoffs], Vec::new()),
        "github-app" => (&[Source::GithubApp], Vec::new()),
        "waiting-on-agents" => (&[Source::WaitingOnAgents], Vec::new()),
        "run-failed" | "run-unclaimed" | "node-login" | "node-offline" => {
            (&[Source::Fleet], Vec::new())
        }
        "config-change" | "config-refused" | "sink-stopped" => (&[Source::Config], Vec::new()),
        "reply" => return reply_card(state, subject).await,
        _ => return Ok(None),
    };
    let mut labels = Labels::load(&*state.store).await?.only(tasks);
    let mut cards = cards_from(state, &mut labels, from).await?;
    // A PR card may hold a follow-up's reason (`fixer_needs`), which its fingerprint covers:
    // fold it in as the full read does (follow-ups are not among the card's own tasks).
    if from.iter().any(|s| PR_SOURCES.contains(s)) {
        let mut every = Labels::load(&*state.store).await?;
        let all = settings::all_effective(&*state.store).await?;
        fixer_needs(&mut every, &all, state.clock.now(), &mut cards).await?;
    }
    Ok(cards.into_iter().find(|c| c.key == key))
}

/// The builders whose cards name a PR, which a "PR needs a fixer" reason folds into.
const PR_SOURCES: [Source; 6] = [
    Source::Delivery,
    Source::Conflict,
    Source::Overlap,
    Source::ReviewCap,
    Source::RepeatedDequeue,
    Source::StaleHolders,
];

/// A reply card's identity, from its message: what `card_by_key` checks for `reply:<id>`.
async fn reply_card(state: &AppState, id: &str) -> StoreResult<Option<NeedCard>> {
    let Ok(id) = id.parse::<crate::domain::MessageId>() else {
        return Ok(None);
    };
    let Some(m) = state.store.get_message(id).await? else {
        return Ok(None);
    };
    if m.kind == MessageKind::Plan {
        return Ok(None);
    }
    Ok(Some(NeedCard {
        merge: None,
        spec_change: None,
        question: None,
        need: Need::Reply,
        class: Need::Reply.class(),
        aspect: m.importance.as_str(),
        title: m.subject.clone().unwrap_or_default(),
        href: format!("/ui/activity?m={}", m.id),
        project: None,
        agent: None,
        task_title: None,
        preview: None,
        plan_html: None,
        plan_only: false,
        plan_model: None,
        plan_specs: Vec::new(),
        plan_order: None,
        waited: String::new(),
        since: m.created_at.format(&Rfc3339).unwrap_or_default(),
        task_id: None,
        plan_id: None,
        plan_auto: None,
        message_id: Some(m.id.to_string()),
        importance: m.importance.as_str(),
        options: Vec::new(),
        reply: None,
        reply_task: None,
        request_head: None,
        request_version: None,
        pr_url: None,
        autonomy_project: None,
        stall: None,
        handoff_id: None,
        app_checklist: None,
        config: None,
        key: format!("reply:{}", m.id),
        fingerprint: fingerprint(&[&m.id.to_string()]),
        about: None,
        also_unblocks: Vec::new(),
        stall_line: None,
        lost_work: None,
        subject: None,
        priority: None,
    }))
}

/// Open source-install approvals among the open `pending` changes, optionally narrowed to
/// one pending-change id for a hide.
fn source_install_needs(
    pending: Vec<PendingChange>,
    now: OffsetDateTime,
    only: Option<&str>,
) -> Vec<NeedCard> {
    let mut cards = Vec::new();
    for change in pending
        .into_iter()
        .filter(|c| {
            c.kind == "source_install"
                || c.kind == crate::service::sources::updates::KIND
                || c.kind == crate::service::plugin_asks::COMMIT_KIND
        })
        .filter(|c| only.is_none_or(|id| c.id.to_string() == id))
    {
        let (need, title, preview) = if change.kind == crate::service::plugin_asks::COMMIT_KIND {
            let v = change.to_value.clone().unwrap_or_default();
            let at = |k: &str| v.get(k).and_then(|s| s.as_str()).unwrap_or("").to_owned();
            (
                Need::PluginCommit,
                peer_line(&change.subject, TITLE_CUT),
                Some(peer_line(
                    &format!(
                        "{} on {}/{} is installed at {}; the owner approved {}. Reinstall it \
                         on that machine at the approved commit, or approve the new commit.",
                        at("plugin"),
                        at("host"),
                        at("harness"),
                        at("installed_commit"),
                        at("approved_commit"),
                    ),
                    PREVIEW,
                )),
            )
        } else if change.kind == "source_install" {
            (
                Need::SourceInstall,
                peer_line(&change.subject, TITLE_CUT),
                change.to_value.as_ref().map(source_approval_preview),
            )
        } else {
            let v = change.to_value.clone().unwrap_or_default();
            let (need, title) = source_update_title(&change.subject, &v);
            (
                need,
                peer_line(&title, TITLE_CUT),
                Some(source_update_preview(&v)),
            )
        };
        cards.push(NeedCard {
            merge: None,
            spec_change: None,
            question: None,
            need,
            class: need.class(),
            aspect: "plan-submitted",
            title,
            href: "/ui/".into(),
            project: None,
            agent: None,
            task_title: None,
            preview,
            plan_html: None,
            plan_only: false,
            plan_model: None,
            plan_specs: Vec::new(),
            plan_order: None,
            waited: waited(now, change.created_at),
            since: change.created_at.format(&Rfc3339).unwrap_or_default(),
            task_id: Some(change.id.to_string()),
            plan_id: None,
            plan_auto: None,
            message_id: None,
            importance: "high",
            options: Vec::new(),
            reply: None,
            reply_task: None,
            request_head: None,
            request_version: None,
            pr_url: None,
            stall: None,
            stall_line: None,
            lost_work: None,
            handoff_id: None,
            app_checklist: None,
            config: change
                .to_value
                .as_ref()
                .filter(|_| need != Need::PluginCommit)
                .map(|v| ConfigCard::Plugin(PluginContents::from_value(v))),
            priority: None,
            autonomy_project: None,
            also_unblocks: Vec::new(),
            subject: None,
            key: format!("{}:{}", change.kind, change.id),
            fingerprint: fingerprint(&[&change.id.to_string()]),
            about: None,
        });
    }
    cards
}

/// The cards of the builders in `from`, in `needs_you`'s order.
async fn cards_from(
    state: &AppState,
    labels: &mut Labels<'_>,
    from: &[Source],
) -> StoreResult<Vec<NeedCard>> {
    let want = |s: Source| from.contains(&s);
    let now = state.clock.now();
    let since = |t: OffsetDateTime| t.format(&Rfc3339).unwrap_or_default();
    let mut cards = Vec::new();

    // A full load labels an agent on most cards: every live agent in one read. (One card,
    // re-read by key, asks for one or two sources and reads its agent alone.)
    if from.len() > 2 {
        labels.prefetch_agents().await?;
    }

    if want(Source::Requests) {
        let mut requests: Vec<Task> = labels.tasks_in(TaskStatus::Requested).await?;
        requests.sort_by_key(|t| (t.created_at, t.id));
        for t in requests {
            let project = labels.project(t.project_id);
            let agent = match t.created_by.ids().0 {
                Some(a) => Some(labels.agent_label(a).await?),
                None => None,
            };
            let waited = waited(now, t.created_at);
            let head = format!(
                "Work request · {} ← {} · {waited}",
                project.name,
                agent.as_deref().unwrap_or("an agent")
            );
            cards.push(NeedCard {
                merge: None,
                spec_change: None,
                question: None,
                need: Need::WorkRequest,
                class: Need::WorkRequest.class(),
                aspect: "plan-submitted",
                title: peer_line(&t.title, TITLE_CUT),
                href: format!("/ui/tasks/{}", t.id),
                project: Some(project),
                agent,
                task_title: None,
                preview: Some(peer_line(&t.body, PREVIEW)),
                plan_html: None,
                plan_only: false,
                plan_model: None,
                plan_specs: Vec::new(),
                plan_order: None,
                waited,
                since: since(t.created_at),
                task_id: Some(t.id.to_string()),
                plan_id: None,
                plan_auto: None,
                message_id: None,
                importance: "high",
                options: Vec::new(),
                reply: None,
                reply_task: None,
                request_head: Some(head),
                request_version: Some(t.version),
                pr_url: None,
                autonomy_project: None,
                stall: None,
                handoff_id: None,
                app_checklist: None,
                config: None,
                key: format!("request:{}", t.id),
                fingerprint: fingerprint(&[&t.version.to_string()]),
                about: Some(t.id),
                also_unblocks: Vec::new(),
                stall_line: None,
                lost_work: None,
                subject: Some(t.id),
                priority: Some(t.priority),
            });
        }
    }
    if want(Source::Plans) {
        let planning: Vec<Task> = labels
            .tasks_in(TaskStatus::Planning)
            .await?
            .into_iter()
            .filter(|t| t.plan_state == PlanState::Submitted)
            .collect();
        // Every planning task's latest plan in one read.
        let planning_ids: Vec<TaskId> = planning.iter().map(|t| t.id).collect();
        let mut latest: std::collections::HashMap<TaskId, Message> = if planning_ids.is_empty() {
            std::collections::HashMap::new()
        } else {
            state
                .store
                .latest_thread_messages(&planning_ids, MessageKind::Plan)
                .await?
                .into_iter()
                .filter_map(|m| Some((m.task_id?, m)))
                .collect()
        };
        // The model each latest plan was written on, from its `plan_submitted` event.
        let submitted: std::collections::HashMap<TaskId, TaskEvent> = if planning_ids.is_empty() {
            std::collections::HashMap::new()
        } else {
            state
                .store
                .latest_task_events(&planning_ids, TaskEventKind::PlanSubmitted)
                .await?
                .into_iter()
                .map(|e| (e.task_id, e))
                .collect()
        };
        let mut plans = Vec::with_capacity(planning.len());
        for t in planning {
            let Some(plan) = latest.remove(&t.id) else {
                continue;
            };
            let at = plan.created_at;
            plans.push((t, Some(plan), at));
        }
        plans.sort_by_key(|(_, _, at)| *at);
        let mut auto = super::plan_auto::chips_of(&*state.store, submitted.values(), now).await?;
        for (t, plan, at) in plans {
            let agent = match t.owner_agent_id {
                Some(a) => Some(labels.agent_label(a).await?),
                None => None,
            };
            let plan_fp =
                fingerprint(&[&plan.as_ref().map(|p| p.id.to_string()).unwrap_or_default()]);
            let plan_order = match &plan {
                Some(p) => {
                    crate::service::rank::preview_of(
                        &*state.store,
                        t.project_id,
                        submitted.get(&t.id),
                        p.id,
                    )
                    .await?
                }
                None => None,
            };
            cards.push(NeedCard {
                merge: None,
                spec_change: None,
                question: None,
                need: Need::ApprovePlan,
                class: Need::ApprovePlan.class(),
                aspect: "plan-submitted",
                title: t.title.clone(),
                href: format!("/ui/tasks/{}#plan", t.id),
                project: Some(labels.project(t.project_id)),
                agent,
                task_title: None,
                preview: None,
                plan_html: plan
                    .as_ref()
                    .map(|p| super::markdown::render(&p.body, None)),
                plan_only: t.plan_only,
                plan_model: plan
                    .as_ref()
                    .map(|p| plan_model_words(submitted.get(&t.id), p)),
                plan_specs: plan
                    .as_ref()
                    .map(|p| crate::service::specs::of_plan(submitted.get(&t.id), p.id))
                    .unwrap_or_default(),
                plan_order,
                waited: waited(now, at),
                since: since(at),
                task_id: Some(t.id.to_string()),
                plan_id: plan.as_ref().map(|p| p.id.to_string()),
                plan_auto: auto.remove(&t.id),
                message_id: None,
                importance: "high",
                options: plan.map(|p| p.options).unwrap_or_default(),
                reply: None,
                reply_task: None,
                request_head: None,
                request_version: None,
                pr_url: None,
                autonomy_project: None,
                stall: None,
                handoff_id: None,
                app_checklist: None,
                config: None,
                key: format!("plan:{}", t.id),
                fingerprint: plan_fp,
                about: Some(t.id),
                also_unblocks: Vec::new(),
                stall_line: None,
                lost_work: None,
                subject: Some(t.id),
                priority: Some(t.priority),
            });
        }
    }
    if want(Source::SpecChanges) {
        cards.extend(spec_changes(state, labels, now).await?);
    }
    if want(Source::Blocked) {
        cards.extend(blocked_on_you(state, labels, now).await?);
    }
    if want(Source::PlanningStops) {
        cards.extend(planning_stops(state, labels, now).await?);
    }
    if want(Source::KeepsReleasing) {
        cards.extend(keeps_releasing(state, labels, now).await?);
    }

    let all = settings::all_effective(&*state.store).await?;
    if want(Source::Reviews) {
        // A review is a Problem (its agent finishes its own reviewed work first), shown once it
        // has lasted the grace period from when the task entered `review`; one the human asked
        // for (a task the human created) is a Decision, shown at once.
        let mut reviews = Vec::new();
        let in_review = labels.tasks_in(TaskStatus::Review).await?;
        let starts = review_starts(state, &in_review).await?;
        for t in in_review {
            let at = starts.get(&t.id).copied().unwrap_or(t.created_at);
            let human = t.created_by == Actor::Human;
            if human || escalated(&all, t.project_id, Need::Review, at, now) {
                reviews.push((t, at, human));
            }
        }
        reviews.sort_by_key(|(_, at, _)| *at);
        for (t, at, human) in reviews {
            let agent = match t.owner_agent_id {
                Some(a) => Some(labels.agent_label(a).await?),
                None => None,
            };
            cards.push(NeedCard {
                merge: None,
                spec_change: None,
                question: None,
                need: Need::Review,
                // A review the human asked for is a Decision; an agent's is a Problem.
                class: if human {
                    Class::Decision
                } else {
                    Class::Problem
                },
                aspect: "review",
                title: t.title.clone(),
                href: format!("/ui/tasks/{}", t.id),
                project: Some(labels.project(t.project_id)),
                agent,
                task_title: None,
                preview: None,
                plan_html: None,
                plan_only: false,
                plan_model: None,
                plan_specs: Vec::new(),
                plan_order: None,
                waited: waited(now, at),
                since: since(at),
                task_id: None,
                plan_id: None,
                plan_auto: None,
                message_id: None,
                importance: "high",
                options: Vec::new(),
                reply: None,
                reply_task: None,
                request_head: None,
                request_version: None,
                pr_url: None,
                autonomy_project: None,
                stall: None,
                handoff_id: None,
                app_checklist: None,
                config: None,
                key: format!("review:{}", t.id),
                fingerprint: fingerprint(&[&since(at)]),
                about: Some(t.id),
                also_unblocks: Vec::new(),
                stall_line: None,
                lost_work: None,
                subject: human.then_some(t.id),
                priority: Some(t.priority),
            });
        }
    }
    if want(Source::Delivery) || want(Source::Conflict) {
        // The delivery and conflict cards read the PRs of claimed and delivering tasks, the
        // stale holder cards those of review ones too: one read.
        let mut active: Vec<TaskId> = Vec::new();
        for status in [
            TaskStatus::Claimed,
            TaskStatus::Delivering,
            TaskStatus::Review,
        ] {
            active.extend(labels.tasks_in(status).await?.iter().map(|t| t.id));
        }
        if !active.is_empty() {
            labels.task_prs(&active).await?;
        }
    }
    if want(Source::Delivery) {
        cards.extend(delivery_needs(state, labels, &all, now).await?);
    }
    if want(Source::Releases) {
        cards.extend(no_release_needs(state, labels, now).await?);
    }
    if want(Source::Conflict) {
        cards.extend(conflict_needs(state, labels, &all, now).await?);
    }
    if want(Source::Overlap) {
        cards.extend(overlap_needs(state, labels, &all, now).await?);
    }
    if want(Source::ReviewCap) {
        cards.extend(review_cap_needs(state, labels, &all, now).await?);
    }
    if want(Source::RepeatedDequeue) {
        cards.extend(repeated_dequeue_needs(state, labels, now).await?);
    }
    if want(Source::ReadyToMerge) {
        cards.extend(ready_to_merge_needs(state, labels, now).await?);
    }
    if want(Source::StaleHolders) {
        for c in stale_holder_needs(state, labels, &all, now).await? {
            // One card per task: a PR card already about it carries the line and Release.
            // Before the fixer fold, as `card_by_key` folds, so fingerprints match.
            match cards.iter_mut().find(|p| {
                p.about == c.about && matches!(p.need, Need::CiFailing | Need::PrConflict)
            }) {
                Some(p) => {
                    // A hide of the PR card alone does not hide the holder's Release.
                    p.fingerprint = fingerprint(&[&p.fingerprint, "stale-holder"]);
                    p.stall_line = c.stall_line;
                    p.lost_work = c.lost_work;
                    p.stall = c.stall;
                }
                None => cards.push(c),
            }
        }
    }
    if want(Source::Fixers) {
        fixer_needs(labels, &all, now, &mut cards).await?;
    }
    if want(Source::BusySilence) {
        cards.extend(busy_silence_needs(state, labels, &all, now).await?);
    }
    if want(Source::Stalled) {
        cards.extend(stalled_needs(state, labels, &all, now).await?);
    }
    if want(Source::Handoffs) {
        cards.extend(handoff_needs(state, labels, now).await?);
    }
    if want(Source::GithubApp) {
        cards.extend(github_app_needs(state, now).await);
    }
    if want(Source::WaitingOnAgents) {
        cards.extend(waiting_needs(state, labels, now).await?);
    }
    if want(Source::Fleet) {
        cards.extend(fleet_needs(state, labels, &all, now).await?);
    }
    // Config change cards and source-install cards share one read of the open changes.
    let pending = if want(Source::Config) || want(Source::Installs) {
        state.store.open_pending_changes().await?
    } else {
        Vec::new()
    };
    if want(Source::Config) {
        cards.extend(config_needs(state, labels, &pending, now).await?);
        cards.extend(sink_needs(state, labels, now).await?);
    }
    if want(Source::Installs) {
        cards.extend(source_install_needs(pending, now, None));
    }

    if want(Source::Replies) {
        // A read-only peek: showing the strip must not mark anything delivered. Each message
        // meets its own project's `needs_you.min_importance`, in the store, before the limit.
        let thresholds = all.attention_thresholds();
        // Snoozed replies are read apart, so they never crowd the rest out of the limit.
        let (mut messages, snoozed) = state
            .store
            .human_attention_split(MESSAGE_LIMIT, &thresholds, now)
            .await?;
        messages.extend(snoozed);
        messages.sort_by_key(|m| m.created_at);
        // The threads' titles in one read, not one per card.
        let threads: Vec<TaskId> = messages.iter().filter_map(|m| m.task_id).collect();
        labels.prefetch_titles(&threads).await?;
        for m in messages {
            let agent = match m.from {
                Actor::Agent(a, _) => Some(labels.agent_label(a).await?),
                Actor::Human => None,
            };
            let task_title = match m.task_id {
                Some(t) => labels.task_title(t).await?,
                None => None,
            };
            let title = m
                .subject
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| clip(&m.body).chars().take(80).collect());
            cards.push(NeedCard {
                merge: None,
                spec_change: None,
                question: None,
                need: Need::Reply,
                class: Need::Reply.class(),
                aspect: m.importance.as_str(),
                title,
                href: format!("/ui/activity?m={}", m.id),
                project: m.project_id.map(|p| labels.project(p)),
                agent,
                task_title,
                preview: Some(clip(&m.body)),
                plan_html: None,
                plan_only: false,
                plan_model: None,
                plan_specs: Vec::new(),
                plan_order: None,
                waited: waited(now, m.created_at),
                since: since(m.created_at),
                task_id: None,
                plan_id: None,
                plan_auto: None,
                message_id: Some(m.id.to_string()),
                importance: m.importance.as_str(),
                reply: if m.options.is_empty() {
                    None
                } else {
                    reply_target(&m)
                },
                options: m.options,
                reply_task: None,
                request_head: None,
                request_version: None,
                pr_url: None,
                autonomy_project: None,
                stall: None,
                handoff_id: None,
                app_checklist: None,
                config: None,
                key: format!("reply:{}", m.id),
                fingerprint: fingerprint(&[&m.id.to_string()]),
                about: None,
                also_unblocks: Vec::new(),
                stall_line: None,
                lost_work: None,
                subject: None,
                priority: None,
            });
        }
    }
    let escalated_tasks: std::collections::HashSet<TaskId> = cards
        .iter()
        .filter(|c| matches!(c.need, Need::Stalled | Need::NoProgress))
        .filter_map(|c| c.about)
        .collect();
    cards.retain(|c| {
        c.need != Need::BusySilence || !c.about.is_some_and(|id| escalated_tasks.contains(&id))
    });
    fold_waiting(labels, &mut cards).await?;
    // Within each run of one kind, higher priority first; ties keep the kind's own order.
    for run in cards.chunk_by_mut(|a, b| a.need == b.need) {
        run.sort_by_key(|c| std::cmp::Reverse(c.priority.unwrap_or_default().rank()));
    }
    Ok(cards)
}

/// A `source_update` card's need and title: a review, an automatic update, or a moved repo.
fn source_update_title(repo: &str, v: &serde_json::Value) -> (Need, String) {
    let short = |key: &str| {
        let sha = v[key].as_str().unwrap_or_default();
        sha.get(..7).unwrap_or(sha).to_owned()
    };
    match v["kind"].as_str() {
        Some("auto") => (
            Need::SourceAutoUpdated,
            format!(
                "{repo} changed without review: {} to {}",
                short("from"),
                short("to")
            ),
        ),
        Some("gone") => (
            Need::SourceUpdate,
            format!(
                "{repo} moved, was deleted or was transferred: pinned at {}",
                short("from")
            ),
        ),
        _ => (
            Need::SourceUpdate,
            format!("{repo} update: {} to {}", short("from"), short("to")),
        ),
    }
}

/// A `source_update` card's preview: why it needs review and which files changed.
fn source_update_preview(v: &serde_json::Value) -> String {
    let mut parts = Vec::new();
    if v["kind"] == "gone" {
        parts.push(
            "The repository no longer answers at this name. The pinned snapshot keeps serving; \
             approve to follow it again, reject to keep it pinned."
                .to_owned(),
        );
    }
    if v["rewritten"] == true {
        parts.push(
            "The new commit does not contain the approved one: the history was rewritten or \
             the repository was deleted and re-created, possibly by someone else."
                .to_owned(),
        );
    }
    if let Some(reasons) = v["reasons"].as_array().filter(|r| !r.is_empty()) {
        let reasons: Vec<&str> = reasons.iter().filter_map(|r| r.as_str()).collect();
        parts.push(format!("Needs review: {}", reasons.join("; ")));
    }
    // The per-file diffs stay on the change for the Agent context page; the card names files.
    for file in v["files"].as_array().into_iter().flatten() {
        let path = file["path"].as_str().unwrap_or_default();
        let status = file["status"].as_str().unwrap_or_default();
        parts.push(format!("{status} {path}"));
    }
    if let Some(more) = v["more_files"].as_u64().filter(|n| *n > 0) {
        parts.push(format!("and {more} more files"));
    }
    peer_line(&parts.join(" · "), PREVIEW)
}

fn source_approval_preview(value: &serde_json::Value) -> String {
    let mut parts = vec![
        value
            .get("warning")
            .and_then(|v| v.as_str())
            .unwrap_or("Review executable plugin content before approving.")
            .to_owned(),
    ];
    if let Some(skills) = value.get("skills").and_then(|v| v.as_array()) {
        for skill in skills.iter().take(3) {
            if let Some(name) = skill.get("name").and_then(|v| v.as_str()) {
                let body = skill.get("body").and_then(|v| v.as_str()).unwrap_or("");
                parts.push(format!("Skill {name}: {}", peer_line(body, 100)));
            }
        }
        if skills.len() > 3 {
            parts.push(format!("and {} more skills", skills.len() - 3));
        }
    }
    if let Some(external) = value.get("external").and_then(|v| v.as_array()) {
        for source in external.iter().take(3) {
            let Some(repo) = source.get("repo").and_then(|v| v.as_str()) else {
                continue;
            };
            let revision = source
                .get("resolved_sha")
                .and_then(|v| v.as_str())
                .or_else(|| source.get("reference").and_then(|v| v.as_str()));
            parts.push(match revision {
                Some(revision) => format!("External repository {repo} @ {revision}"),
                None => format!("External repository {repo}"),
            });
        }
        if external.len() > 3 {
            parts.push(format!(
                "and {} more external repositories",
                external.len() - 3
            ));
        }
    }
    if let Some(dropped) = value.get("dropped").and_then(|v| v.as_array()) {
        parts.extend(dropped.iter().take(3).filter_map(|x| {
            x.get("path")
                .and_then(|v| v.as_str())
                .map(|path| format!("Dropped executable part: {path}"))
        }));
    }
    peer_line(&parts.join(" · "), PREVIEW)
}

/// When each task (now in `review`) entered review: the latest event that moves a task there,
/// `review` (its owner sent it) or `children_complete` (its last subtask finished and the
/// parent rule moved it). Never `updated_at`, which an edit or a priority change moves; a
/// task with neither event is absent (it counts from its creation). Two reads for all the
/// tasks.
async fn review_starts(
    state: &AppState,
    tasks: &[Task],
) -> StoreResult<std::collections::HashMap<TaskId, OffsetDateTime>> {
    use crate::domain::TaskEventKind;
    let mut at: std::collections::HashMap<TaskId, OffsetDateTime> =
        std::collections::HashMap::new();
    if tasks.is_empty() {
        return Ok(at);
    }
    let ids: Vec<TaskId> = tasks.iter().map(|t| t.id).collect();
    for kind in [TaskEventKind::Review, TaskEventKind::ChildrenComplete] {
        for e in state.store.latest_task_events(&ids, kind).await? {
            let slot = at.entry(e.task_id).or_insert(e.at);
            *slot = (*slot).max(e.at);
        }
    }
    Ok(at)
}

/// Fold duplicates: a blocked task that waits on another task (`waiting_on.task`) whose
/// Decision card is in the strip is not a card of its own; that card gets "Also unblocks:
/// <title>" instead, longest-blocked first. The card's decision is what unblocks both.
async fn fold_waiting(labels: &mut Labels<'_>, cards: &mut [NeedCard]) -> StoreResult<()> {
    let decisions: std::collections::HashSet<TaskId> = cards
        .iter()
        .filter(|c| c.class == Class::Decision)
        .filter_map(|c| c.subject)
        .collect();
    if decisions.is_empty() {
        return Ok(());
    }
    let mut waiting: Vec<(TaskId, OffsetDateTime, String)> = labels
        .tasks_in(TaskStatus::Blocked)
        .await?
        .into_iter()
        .filter_map(|t| {
            let b = t.block.as_ref()?;
            let on = b.waiting_on.as_ref()?.task()?;
            decisions
                .contains(&on)
                .then(|| (on, b.since.unwrap_or(t.updated_at), t.title.clone()))
        })
        .collect();
    waiting.sort_by_key(|(_, at, _)| *at);
    for (on, _, title) in waiting {
        for c in cards.iter_mut().filter(|c| c.subject == Some(on)) {
            c.also_unblocks.push(peer_line(&title, TITLE_CUT));
        }
    }
    Ok(())
}

/// Whether a card is for something only the human can decide, or an agent-side problem its
/// agent gets a chance to fix first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Shown at once, never deferred.
    Decision,
    /// Shown once it has lasted its project's grace period (`escalate_after`).
    Problem,
}

/// How long a card of `kind` must have lasted before Needs you shows it, under one project's
/// settings; `None` never shows it.
///
/// - Decisions: at once.
/// - PR conflict and overlap: `needs_you.conflict_after_hours` when it is set for the project
///   or the owner (0: never), else `needs_you.escalate_after_hours`.
/// - PR needs a fixer: at once. Its own trigger, `work.followup_owner_grace` unclaimed, is
///   its grace period.
/// - Stalled: at once. Its own trigger, `work.stall_minutes` of no activity, is its grace
///   period; waiting the escalation hours on top would hide a dead session for most of a day.
/// - Every other problem: `needs_you.escalate_after_hours` (0: at once).
///
/// A review of a task the human created is a Decision; its builder does not ask.
pub fn escalate_after(settings: &Effective, kind: Need) -> Option<Duration> {
    let escalate = || Some(Duration::hours(settings.escalate_after_hours()));
    match kind {
        _ if kind.class() == Class::Decision => Some(Duration::ZERO),
        // Their own triggers (the last retry, the unclaimed alert, runs waiting) are their
        // grace periods.
        Need::Stalled
        | Need::PrFixer
        | Need::RunFailed
        | Need::RunUnclaimed
        | Need::NodeOffline => Some(Duration::ZERO),
        Need::PrConflict | Need::PrOverlap => match settings.conflict_after_hours() {
            Some(set) => set.map(Duration::hours),
            None => escalate(),
        },
        _ => escalate(),
    }
}

/// Whether a card of `kind` in `project` whose situation started at `start` has lasted long
/// enough to show (`escalate_after`).
fn escalated(
    all: &settings::AllEffective,
    project: ProjectId,
    kind: Need,
    start: OffsetDateTime,
    now: OffsetDateTime,
) -> bool {
    escalate_after(all.get(Some(project)), kind).is_some_and(|after| now - start >= after)
}

/// Linked PRs removed from their merge queue at least twice on the current head in 24 hours.
/// Only claimed and delivering tasks belong in Needs-you; the Store query additionally checks
/// that each action still matches the task's current linked PR head.
async fn repeated_dequeue_needs(
    state: &AppState,
    labels: &mut Labels<'_>,
    now: OffsetDateTime,
) -> StoreResult<Vec<NeedCard>> {
    // The evidence first: it is usually empty, and then no task list is read for it.
    let evidence = state
        .store
        .repeated_dequeues_since(now - Duration::hours(24))
        .await?;
    if evidence.is_empty() {
        return Ok(Vec::new());
    }
    let mut active = Vec::new();
    for status in [TaskStatus::Claimed, TaskStatus::Delivering] {
        active.extend(labels.tasks_in(status).await?);
    }
    let by_id: std::collections::HashMap<TaskId, Task> =
        active.into_iter().map(|task| (task.id, task)).collect();
    let ids: Vec<TaskId> = by_id.keys().copied().collect();
    let linked = labels.task_prs(&ids).await?;
    let since = |t: OffsetDateTime| t.format(&Rfc3339).unwrap_or_default();
    let mut cards = Vec::new();
    for removal in evidence {
        let task_id = TaskId::from(removal.task_id);
        let Some(task) = by_id.get(&task_id) else {
            continue;
        };
        let Some(pr) = linked.iter().find(|pr| {
            pr.task_id == task_id
                && pr.number == Some(removal.key.number)
                && pr.repo.eq_ignore_ascii_case(&removal.key.repo_path)
                && pr.head_sha.as_deref() == Some(removal.head_sha.as_str())
                && pr.state == crate::domain::PrState::Open
        }) else {
            continue;
        };
        let latest = since(removal.latest_at);
        let identity = fingerprint(&[
            &removal.key.forge,
            &removal.key.host,
            &removal.key.repo_path,
            &removal.key.number.to_string(),
        ]);
        let key = format!("repeated-dequeue:{task_id}:{identity}");
        let fingerprint = fingerprint(&[
            &removal.key.forge,
            &removal.key.host,
            &removal.key.repo_path,
            &removal.key.number.to_string(),
            &removal.head_sha,
            &removal.count.to_string(),
            &latest,
        ]);
        cards.push(NeedCard {
            merge: None,
            spec_change: None,
            question: None,
            need: Need::RepeatedDequeue,
            class: Need::RepeatedDequeue.class(),
            aspect: "review",
            title: task.title.clone(),
            href: format!("/ui/tasks/{task_id}"),
            project: Some(labels.project(task.project_id)),
            agent: None,
            task_title: None,
            preview: Some(format!(
                "PR #{} has been removed from its merge queue {} times in the last 24 hours.",
                removal.key.number, removal.count
            )),
            plan_html: None,
            plan_only: false,
            plan_model: None,
            plan_specs: Vec::new(),
            plan_order: None,
            waited: waited(now, removal.latest_at),
            since: latest,
            task_id: None,
            plan_id: None,
            plan_auto: None,
            message_id: None,
            importance: "high",
            options: Vec::new(),
            reply: None,
            reply_task: None,
            request_head: None,
            request_version: None,
            pr_url: Some(pr.url.clone()),
            autonomy_project: None,
            stall: None,
            handoff_id: None,
            app_checklist: None,
            config: None,
            priority: Some(task.priority),
            also_unblocks: Vec::new(),
            stall_line: None,
            lost_work: None,
            subject: None,
            key,
            fingerprint,
            about: Some(task_id),
        });
    }
    cards.sort_by_key(|card| card.since.clone());
    Ok(cards)
}

/// "Ready to merge": one card per stack whose bottom PRs are ready and that auto-merge won't
/// take (`owner_merge::MergeStatus::card`), keyed on the bottom PR's task. Its fingerprint
/// covers the ready run's PRs and heads, the risk and the ready count, so a push or a PR that
/// becomes ready brings back a snoozed card.
async fn ready_to_merge_needs(
    state: &AppState,
    labels: &mut Labels<'_>,
    now: OffsetDateTime,
) -> StoreResult<Vec<NeedCard>> {
    // The in-flight tasks and their PRs come from the reads the other PR cards share.
    if labels.tasks_in(TaskStatus::Delivering).await?.is_empty() {
        return Ok(Vec::new());
    }
    let mut tasks = Vec::new();
    for status in crate::service::delivery::owner_merge::IN_FLIGHT {
        tasks.extend(labels.tasks_in(status).await?);
    }
    let ids: Vec<TaskId> = tasks.iter().map(|t| t.id).collect();
    let prs = labels.task_prs(&ids).await?;
    let stacks = match state
        .delivery
        .stacks_of(state.merger.as_deref(), &tasks, prs)
        .await
    {
        Ok(s) => s,
        Err(crate::service::delivery::DeliveryError::Store(e)) => return Err(e),
        Err(e) => {
            eprintln!("axl: ready-to-merge cards skipped: {e}");
            return Ok(Vec::new());
        }
    };
    let mut cards = Vec::new();
    for s in stacks.into_iter().filter(|s| s.card()) {
        let Some(task) = tasks.iter().find(|t| t.id == s.task) else {
            continue;
        };
        let chain = s
            .prs
            .iter()
            .map(|p| format!("#{}", p.number))
            .collect::<Vec<_>>()
            .join(" → ");
        let mut preview = format!("{} · {} · {chain}", s.ready_words(), s.risk_word());
        if let Some(why) = &s.gave_up {
            preview = format!("{why} · {preview}");
        }
        let pr_url = s.prs.first().map(|p| p.url.clone());
        let fingerprint = s.fingerprint.clone();
        cards.push(NeedCard {
            spec_change: None,
            merge: Some(s),
            question: None,
            need: Need::ReadyToMerge,
            class: Need::ReadyToMerge.class(),
            aspect: "plan-submitted",
            title: peer_line(&task.title, TITLE_CUT),
            href: format!("/ui/tasks/{}", task.id),
            project: Some(labels.project(task.project_id)),
            agent: None,
            task_title: None,
            preview: Some(preview),
            plan_html: None,
            plan_only: false,
            plan_model: None,
            plan_specs: Vec::new(),
            plan_order: None,
            waited: waited(now, task.updated_at),
            since: task.updated_at.format(&Rfc3339).unwrap_or_default(),
            task_id: None,
            plan_id: None,
            plan_auto: None,
            message_id: None,
            importance: "high",
            options: Vec::new(),
            reply: None,
            reply_task: None,
            request_head: None,
            request_version: None,
            pr_url,
            autonomy_project: None,
            stall: None,
            handoff_id: None,
            app_checklist: None,
            config: None,
            priority: Some(task.priority),
            also_unblocks: Vec::new(),
            stall_line: None,
            lost_work: None,
            subject: Some(task.id),
            key: format!("ready-to-merge:{}", task.id),
            fingerprint,
            about: Some(task.id),
        });
    }
    Ok(cards)
}

/// "PR needs a fixer": open follow-up subtasks (`service::delivery::followup`) no agent has
/// claimed for their project's `work.followup_owner_grace`, counted from when the subtask was
/// made. Cards already in `cards` about the same task and PR (CI failing, PR conflict, review
/// cap) get the reason added instead of a card of its own. Oldest first.
async fn fixer_needs(
    labels: &mut Labels<'_>,
    all: &settings::AllEffective,
    now: OffsetDateTime,
    cards: &mut Vec<NeedCard>,
) -> StoreResult<()> {
    use crate::service::delivery::followup::{self, followup_round};
    let mut open: Vec<(Task, TaskId, followup::FollowupKind, i64, String)> = labels
        .tasks_in(TaskStatus::Open)
        .await?
        .into_iter()
        .filter(|t| t.owner_agent_id.is_none())
        .filter_map(|t| {
            let parent = t.parent_id?;
            let (kind, number, repo) = followup_round(&t)?;
            let pull = format!("/{repo}/pull/{number}");
            let grace = Duration::minutes(all.get(Some(t.project_id)).followup_owner_grace());
            (now - t.created_at > grace).then_some((t, parent, kind, number, pull))
        })
        .collect();
    open.sort_by_key(|(t, ..)| (t.created_at, t.id));
    // The tasks the PR cards are about (read already by their builders), to tell which PR
    // task a follow-up fixes.
    let mut about: std::collections::HashMap<TaskId, Task> = std::collections::HashMap::new();
    if !open.is_empty() {
        for status in [TaskStatus::Claimed, TaskStatus::Delivering] {
            about.extend(
                labels
                    .tasks_in(status)
                    .await?
                    .into_iter()
                    .map(|t| (t.id, t)),
            );
        }
    }
    let parents: Vec<TaskId> = open.iter().map(|(_, p, ..)| *p).collect();
    labels.prefetch_titles(&parents).await?;
    for (t, parent, kind, number, pull) in open {
        let reason = format!(
            "Its {} follow-up has waited {} and no agent has claimed it; the task's owner is \
             away.",
            kind.label(),
            waited(now, t.created_at)
        );
        // Cards already about this PR of the parent say it, with the reason added: every one,
        // so checking one card by key (`card_by_key`) folds it the same way.
        let mut folded = false;
        for c in cards.iter_mut().filter(|c| {
            let fixes = match c.about {
                Some(id) if id == parent => true,
                Some(id) => about.get(&id).is_some_and(|a| followup::fixes(&t, a)),
                None => false,
            };
            fixes && c.pr_url.as_deref().is_some_and(|u| u.ends_with(&pull))
        }) {
            c.preview = Some(match c.preview.take() {
                Some(p) => format!("{p}. {reason}"),
                None => reason.clone(),
            });
            // A new follow-up brings a hidden card back.
            c.fingerprint = fingerprint(&[&c.fingerprint, &t.id.to_string()]);
            folded = true;
        }
        if folded {
            continue;
        }
        cards.push(NeedCard {
            merge: None,
            spec_change: None,
            question: None,
            need: Need::PrFixer,
            class: Need::PrFixer.class(),
            aspect: "review",
            title: format!("PR #{number} needs a fixer"),
            href: format!("/ui/tasks/{}", t.id),
            project: Some(labels.project(t.project_id)),
            agent: None,
            // The task it fixes: the one it names beside it, else its parent.
            task_title: match about
                .values()
                .find(|a| a.id != parent && followup::fixes(&t, a))
            {
                Some(a) => Some(a.title.clone()),
                None => labels.task_title(parent).await?,
            },
            preview: Some(reason),
            plan_html: None,
            plan_only: false,
            plan_model: None,
            plan_specs: Vec::new(),
            plan_order: None,
            waited: waited(now, t.created_at),
            since: t.created_at.format(&Rfc3339).unwrap_or_default(),
            task_id: None,
            plan_id: None,
            plan_auto: None,
            message_id: None,
            importance: "high",
            options: Vec::new(),
            reply: None,
            reply_task: None,
            request_head: None,
            request_version: None,
            pr_url: None,
            autonomy_project: None,
            stall: None,
            handoff_id: None,
            app_checklist: None,
            config: None,
            key: format!("{}:{}", Need::PrFixer.key(), t.id),
            fingerprint: fingerprint(&[&t.id.to_string()]),
            about: Some(t.id),
            also_unblocks: Vec::new(),
            stall_line: None,
            lost_work: None,
            subject: None,
            priority: Some(t.priority),
        });
    }
    Ok(())
}

/// Delivery cards, only for `delivering` tasks: CI failing, PR closed unmerged, merged into
/// another branch. Oldest first; the actions (Link another PR, Mark done, Force release) are
/// on the task page. A task whose every PR closed unmerged shows after `PR_CLOSED_GRACE`
/// (not the escalation hours), with Complete anyway, Back to open and Cancel on the card.
async fn delivery_needs(
    state: &AppState,
    labels: &mut Labels<'_>,
    all: &settings::AllEffective,
    now: OffsetDateTime,
) -> StoreResult<Vec<NeedCard>> {
    use crate::domain::{CiState, PrState};
    use crate::service::delivery::github::{Stall, stack_stall};
    let mut delivering = labels.tasks_in(TaskStatus::Delivering).await?;
    delivering.sort_by_key(|t| t.updated_at);
    let ids: Vec<TaskId> = delivering.iter().map(|t| t.id).collect();
    // A stall reads every PR of the task's stack (`stack_stall`): its current PR
    // (`current_pr`), and any other merged PR that sits in a stack closed unmerged.
    let mut stacks: std::collections::HashMap<TaskId, Vec<crate::domain::TaskPr>> =
        std::collections::HashMap::new();
    for p in labels.task_prs(&ids).await? {
        stacks.entry(p.task_id).or_default().push(p);
    }
    // Merged PRs' stack parents: a merge into the default branch, or into a parent's branch
    // that follows it, is not a card (`stall`).
    let merged: Vec<crate::domain::TaskPr> = stacks
        .values()
        .flatten()
        .filter(|p| p.state == PrState::Merged)
        .cloned()
        .collect();
    let known = crate::service::delivery::landing::lineage(&*state.store, &merged).await?;
    // The engine marks of every failing PR a card may check for a main-red hold, in one
    // read (not one per PR).
    let mark_keys: Vec<crate::store::PrKey> = delivering
        .iter()
        .flat_map(|t| {
            let key = labels.project(t.project_id).key.clone();
            stacks
                .get(&t.id)
                .into_iter()
                .flatten()
                .filter_map(move |p| super::delivery::main_red_key(&key, p))
        })
        .collect();
    let marks = if mark_keys.is_empty() {
        Vec::new()
    } else {
        state.store.engine_marks_of(&mark_keys).await?
    };
    let mut cards = Vec::new();
    for t in delivering {
        let Some(stack) = stacks.get(&t.id) else {
            continue;
        };
        let stalled = stack_stall(stack, t.delivery_stage, &known);
        // The card is about the stuck PR when one is, else the current one.
        let Some(pr) = stalled
            .as_ref()
            .map(|(p, _)| *p)
            .or_else(|| crate::store::current_pr(stack))
            .filter(|p| p.number.is_some())
        else {
            continue;
        };
        // When the problem started: what "waiting" counts from and the grace period runs
        // from (`checked_at` moves every poll, so it is only a fallback).
        let fallback = pr.checked_at.unwrap_or(t.updated_at);
        let ended = |p: &crate::domain::TaskPr| p.closed_at.or(p.merged_at).unwrap_or(fallback);
        let held_main_red =
            if stalled.is_none() && pr.state == PrState::Open && pr.ci_state == CiState::Failing {
                super::delivery::main_red_key(&labels.project(t.project_id).key, pr)
                    .zip(pr.head_sha.as_deref())
                    .is_some_and(|(key, head)| {
                        let own: Vec<crate::store::EngineMark> =
                            marks.iter().filter(|m| m.key == key).cloned().collect();
                        super::delivery::main_red_hold_in(&own, head, now)
                    })
            } else {
                false
            };
        // Every PR closed unmerged: the task can never leave In PR on its own.
        let all_closed = crate::service::delivery::stuck::closed_since(stack);
        let (need, preview, at) = match stalled.map(|(_, s)| s) {
            Some(Stall::ClosedUnmerged) => match all_closed {
                Some(since) => (
                    Need::PrClosedUnmerged,
                    Some(
                        "Every PR of this task was closed without merging; its agent was asked \
                         to link a replacement or say why"
                            .to_string(),
                    ),
                    since,
                ),
                None => (Need::PrClosedUnmerged, None, ended(pr)),
            },
            Some(Stall::ParentClosed { parent, closed }) => (
                Need::PrClosedUnmerged,
                Some(format!(
                    "Merged into #{parent}'s branch; #{closed} was closed unmerged"
                )),
                // The later of this PR's merge and the stack PR's close.
                known
                    .iter()
                    .filter(|p| p.repo == pr.repo && p.number == Some(closed))
                    .map(ended)
                    .fold(ended(pr), OffsetDateTime::max),
            ),
            Some(Stall::MergedInto(b)) => (
                Need::MergedElsewhere,
                Some(format!("Merged into {b}")),
                ended(pr),
            ),
            None if pr.state == PrState::Open
                && pr.ci_state == CiState::Failing
                && !held_main_red =>
            {
                (
                    Need::CiFailing,
                    (!pr.ci_failing.is_empty())
                        .then(|| format!("Failing: {}", pr.ci_failing.join(", "))),
                    pr.ci_failing_since.unwrap_or(fallback),
                )
            }
            None => continue,
        };
        let shown = if need == Need::PrClosedUnmerged && all_closed.is_some() {
            now - at >= crate::service::delivery::stuck::PR_CLOSED_GRACE
        } else {
            escalated(all, t.project_id, need, at, now)
        };
        if !shown {
            continue;
        }
        // CI failing: the head and the failing checks (a new push that still fails brings a
        // hidden card back); the other kinds: the PR and its head.
        let delivery_fp = if need == Need::CiFailing {
            let mut failing = pr.ci_failing.clone();
            failing.sort();
            fingerprint(&[
                pr.head_sha.as_deref().unwrap_or_default(),
                &failing.join(","),
            ])
        } else {
            pr_fp(pr)
        };
        cards.push(NeedCard {
            merge: None,
            spec_change: None,
            question: None,
            need,
            class: need.class(),
            aspect: if need == Need::CiFailing {
                "blocked"
            } else {
                "review"
            },
            title: t.title.clone(),
            href: format!("/ui/tasks/{}", t.id),
            project: Some(labels.project(t.project_id)),
            agent: match t.owner_agent_id {
                Some(a) => Some(labels.agent_label(a).await?),
                None => None,
            },
            task_title: pr.number.map(|n| format!("PR #{n}")),
            preview,
            plan_html: None,
            plan_only: false,
            plan_model: None,
            plan_specs: Vec::new(),
            plan_order: None,
            waited: waited(now, at),
            since: at.format(&Rfc3339).unwrap_or_default(),
            task_id: None,
            plan_id: None,
            plan_auto: None,
            message_id: None,
            importance: "high",
            options: Vec::new(),
            reply: None,
            // Every PR closed unmerged: the task the card's actions act on.
            reply_task: all_closed
                .filter(|_| need == Need::PrClosedUnmerged)
                .map(|_| t.id.to_string()),
            request_head: None,
            request_version: None,
            pr_url: Some(pr.url.clone()),
            autonomy_project: None,
            stall: None,
            handoff_id: None,
            app_checklist: None,
            config: None,
            key: format!("{}:{}", need.key(), t.id),
            fingerprint: delivery_fp,
            about: Some(t.id),
            also_unblocks: Vec::new(),
            stall_line: None,
            lost_work: None,
            subject: None,
            priority: Some(t.priority),
        });
    }
    Ok(cards)
}

/// "No releases" cards (`stuck::no_release_projects`), one per project: how many merged
/// tasks wait, the oldest, and the release source it reads; Turn off Released acts on it.
async fn no_release_needs(
    state: &AppState,
    labels: &mut Labels<'_>,
    now: OffsetDateTime,
) -> StoreResult<Vec<NeedCard>> {
    use crate::domain::ReleaseSource;
    let found = crate::service::delivery::stuck::no_release_projects(&*state.store, now).await?;
    let oldest: Vec<TaskId> = found.iter().map(|f| f.oldest().0).collect();
    labels.prefetch_titles(&oldest).await?;
    let mut cards = Vec::with_capacity(found.len());
    for f in found {
        let (first, since) = f.oldest();
        let project = labels.project(f.project_id);
        let n = f.tasks.len();
        let title = if n == 1 {
            "1 merged task waits for a release".to_string()
        } else {
            format!("{n} merged tasks wait for a release")
        };
        let source = match f.release_source {
            ReleaseSource::GithubReleases => "GitHub releases",
            ReleaseSource::GithubTags => "GitHub tags",
            ReleaseSource::Generic => "release signals",
            ReleaseSource::None => "none",
        };
        let why = if f.release_source == ReleaseSource::None {
            format!(
                "Released is on, but {} has no release source.",
                project.name
            )
        } else {
            format!(
                "Released is on, but {} has recorded no release since its oldest merged task                  merged {} ago.",
                project.name,
                waited(now, since)
            )
        };
        let prefix = f
            .tag_pattern
            .as_deref()
            .map(|p| format!(", tag prefix {p}"))
            .unwrap_or_default();
        let oldest_title = labels.task_title(first).await?.unwrap_or_default();
        let preview = format!(
            "{why} Oldest: {}. Release source: {source}{prefix}.",
            peer_line(&oldest_title, TITLE_CUT)
        );
        cards.push(NeedCard {
            merge: None,
            question: None,
            spec_change: None,
            need: Need::NoReleases,
            class: Need::NoReleases.class(),
            aspect: "review",
            title,
            href: format!("/ui/projects/{}#delivery", f.project_id),
            project: Some(project),
            agent: None,
            task_title: None,
            preview: Some(preview),
            plan_html: None,
            plan_only: false,
            plan_model: None,
            plan_specs: Vec::new(),
            plan_order: None,
            waited: waited(now, since),
            since: since.format(&Rfc3339).unwrap_or_default(),
            task_id: None,
            plan_id: None,
            plan_auto: None,
            message_id: None,
            importance: "high",
            options: Vec::new(),
            reply: None,
            reply_task: None,
            request_head: None,
            request_version: None,
            pr_url: None,
            autonomy_project: Some(f.project_id.to_string()),
            stall: None,
            handoff_id: None,
            app_checklist: None,
            config: None,
            key: format!("{}:{}", Need::NoReleases.key(), f.project_id),
            // The oldest task and the source: a snooze survives new merges.
            fingerprint: fingerprint(&[&first.to_string(), f.release_source.as_str()]),
            about: Some(first),
            also_unblocks: Vec::new(),
            stall_line: None,
            lost_work: None,
            subject: None,
            priority: None,
        });
    }
    Ok(cards)
}

/// "PR conflict" cards: claimed and delivering tasks whose open PR's latest `pr_conflict`
/// event says it conflicts, recorded at least `escalate_after(PrConflict)` ago. The agent is
/// woken when the conflict starts; the card is for one that outlasts it. Derived on each
/// read, so it goes away once the conflict clears. Oldest first.
/// Conflict events `conflict_needs` reads per page.
const CONFLICT_PAGE: u32 = 20;

async fn conflict_needs(
    state: &AppState,
    labels: &mut Labels<'_>,
    all: &settings::AllEffective,
    now: OffsetDateTime,
) -> StoreResult<Vec<NeedCard>> {
    use crate::domain::{PrState, TaskEventKind};
    use crate::service::delivery::conflict::conflict_word;
    let mut tasks = Vec::new();
    for status in [TaskStatus::Claimed, TaskStatus::Delivering] {
        tasks.extend(
            labels.tasks_in(status).await?.into_iter().filter(|t| {
                escalate_after(all.get(Some(t.project_id)), Need::PrConflict).is_some()
            }),
        );
    }
    let ids: Vec<TaskId> = tasks.iter().map(|t| t.id).collect();
    // The task's current PR (`current_pr`), the one conflicts are tracked for.
    let prs: std::collections::HashMap<TaskId, crate::domain::TaskPr> =
        crate::store::current_by_task(&labels.task_prs(&ids).await?)
            .into_iter()
            // A known word other than `dirty` was recorded as cleared when it was read: no
            // history to look at.
            .filter(|(_, p)| {
                p.state == PrState::Open
                    && p.number.is_some()
                    && conflict_word(p.mergeable.as_deref()) != Some(false)
            })
            .collect();
    // Each task's newest conflict event, in one read: most tasks have none, or their PR's
    // newest one says the conflict cleared, and need no more reads.
    let with_pr: Vec<TaskId> = prs.keys().copied().collect();
    let newest: std::collections::HashMap<TaskId, crate::domain::TaskEvent> = if with_pr.is_empty()
    {
        std::collections::HashMap::new()
    } else {
        state
            .store
            .latest_task_events(&with_pr, TaskEventKind::PrConflict)
            .await?
            .into_iter()
            .map(|e| (e.task_id, e))
            .collect()
    };
    let mut long = Vec::new();
    for t in tasks {
        let Some(pr) = prs.get(&t.id) else {
            continue;
        };
        let Some(latest) = newest.get(&t.id) else {
            continue;
        };
        // The newest is this PR's and not a conflict: the episode below would be empty.
        if let Some(p) = latest.payload.as_ref()
            && p["number"].as_i64() == pr.number
            && p["conflicting"] != true
        {
            continue;
        }
        // The episode: the run of `conflicting: true` events for this PR up to the latest
        // one. A push that still conflicts records another start, which must not reset it.
        // Read newest first, a page of conflict events at a time, back to the episode's
        // start only (not the task's whole history).
        let mut run: Vec<(OffsetDateTime, serde_json::Value)> = Vec::new();
        let mut before = None;
        'pages: loop {
            let page = state
                .store
                .task_events_page(t.id, Some(TaskEventKind::PrConflict), before, CONFLICT_PAGE)
                .await?;
            for e in &page {
                // Only this PR's events: in a stack, another open PR's conflict episode is
                // its own.
                let Some(p) = e.payload.as_ref() else {
                    continue;
                };
                if e.kind != TaskEventKind::PrConflict || p["number"].as_i64() != pr.number {
                    continue;
                }
                if p["conflicting"] != true {
                    break 'pages;
                }
                run.push((e.at, p.clone()));
            }
            match page.last() {
                Some(e) if page.len() == CONFLICT_PAGE as usize => before = Some(e.id),
                _ => break,
            }
        }
        let (Some((_, latest)), Some(&(at, _))) = (run.first(), run.last()) else {
            continue;
        };
        let base = latest["base"].as_str().unwrap_or_default().to_string();
        if escalated(all, t.project_id, Need::PrConflict, at, now) {
            long.push((t, pr.clone(), base, at));
        }
    }
    long.sort_by_key(|(t, _, _, at)| (*at, t.id));
    let mut cards = Vec::with_capacity(long.len());
    for (t, pr, base, at) in long {
        let number = pr.number.unwrap_or_default();
        let base = if base.is_empty() {
            "its base".to_string()
        } else {
            peer_line(&base, 60)
        };
        cards.push(NeedCard {
            merge: None,
            spec_change: None,
            question: None,
            need: Need::PrConflict,
            class: Need::PrConflict.class(),
            aspect: "blocked",
            title: t.title.clone(),
            href: format!("/ui/tasks/{}", t.id),
            project: Some(labels.project(t.project_id)),
            agent: match t.owner_agent_id {
                Some(a) => Some(labels.agent_label(a).await?),
                None => None,
            },
            task_title: None,
            preview: Some(format!(
                "PR #{number} has conflicted with {base} for {}",
                waited(now, at)
            )),
            plan_html: None,
            plan_only: false,
            plan_model: None,
            plan_specs: Vec::new(),
            plan_order: None,
            waited: waited(now, at),
            since: at.format(&Rfc3339).unwrap_or_default(),
            task_id: None,
            plan_id: None,
            plan_auto: None,
            message_id: None,
            importance: "high",
            options: Vec::new(),
            reply: None,
            reply_task: None,
            request_head: None,
            request_version: None,
            pr_url: Some(pr.url.clone()),
            autonomy_project: None,
            stall: None,
            handoff_id: None,
            app_checklist: None,
            config: None,
            key: format!("pr-conflict:{}", t.id),
            fingerprint: pr_fp(&pr),
            about: Some(t.id),
            also_unblocks: Vec::new(),
            stall_line: None,
            lost_work: None,
            subject: None,
            priority: Some(t.priority),
        });
    }
    Ok(cards)
}

/// Shared files named on a "PR overlap" card; the rest are counted.
const OVERLAP_FILES: usize = 3;

/// "PR overlap" cards: pairs of tasks whose open PRs change the same files now (their live
/// `pr` reservations overlap) and have since a `pr_overlap` start recorded at least the
/// project's `escalate_after(PrOverlap)` ago. The episode starts at the
/// first start after the pair's latest stop, from either task's history. Derived on each
/// read, so the card goes away once a PR merges or closes or the files stop overlapping.
/// Oldest first.
async fn overlap_needs(
    state: &AppState,
    labels: &mut Labels<'_>,
    all: &settings::AllEffective,
    now: OffsetDateTime,
) -> StoreResult<Vec<NeedCard>> {
    use crate::domain::{TaskEvent, TaskEventKind};
    use crate::store::{PreparedReservations, ReservationSource};
    let prs: Vec<_> = labels
        .live_reservations(now)
        .await?
        .iter()
        .filter(|r| r.source == ReservationSource::Pr)
        .cloned()
        .collect();
    // One pair per two PRs (`live_reservations` gives one entry per PR, so each PR of a
    // stack pairs on its own, as `pr_overlap` events do), both directions once: from the
    // task with the lower id. Every PR's files are compiled once, not once per pair.
    let prepared = PreparedReservations::new(&prs);
    let mut pairs = Vec::new();
    for (i, r) in prs.iter().enumerate() {
        if escalate_after(all.get(Some(r.task.project_id)), Need::PrOverlap).is_none() {
            continue;
        }
        for j in 0..prs.len() {
            if let Some(o) = prepared.overlap_between(i, j)
                && r.task.id < o.task.id
                && labels.wants(r.task.id)
                && labels.wants(o.task.id)
            {
                pairs.push((r.task.clone(), r.pr, o));
            }
        }
    }
    // Starts (`true`) and stops (`false`) of the pair, from one task's history: `pr_overlap`
    // events between exactly these two PRs (`mine` on this task, `theirs` on the other), so a
    // replacement PR never inherits an older pair's start. Anything that may have ended this
    // task's `pr` reservations is a stop too: a `pr_paths` event with no head (the PR merged
    // or closed) and a PR linked or unlinked (the current PR may have changed).
    let flips = |events: Vec<TaskEvent>, other: TaskId, mine: Option<i64>, theirs: Option<i64>| {
        events.into_iter().filter_map(move |e| {
            let stop = Some((e.at, false));
            match e.kind {
                TaskEventKind::PrOverlap => {
                    let p = e.payload.as_ref()?;
                    (p["other_task"].as_str() == Some(other.to_string().as_str())
                        && p["number"].as_i64() == mine
                        && p["other_number"].as_i64() == theirs)
                        .then_some((e.at, p["overlapping"] == true))
                }
                TaskEventKind::PrPaths
                    if e.payload.as_ref().is_some_and(|p| {
                        p["head_sha"].is_null() && p["number"].as_i64() == mine
                    }) =>
                {
                    stop
                }
                TaskEventKind::PrLinked | TaskEventKind::PrRelinked | TaskEventKind::PrUnlinked => {
                    stop
                }
                _ => None,
            }
        })
    };
    // The paired tasks' events of the kinds `flips` reads, one read per kind for every
    // task, not each task's whole history once per pair; each task's in `task_events` order.
    let mut paired: Vec<TaskId> = pairs
        .iter()
        .flat_map(|(a, _, o)| [a.id, o.task.id])
        .collect();
    paired.sort();
    paired.dedup();
    let mut history: std::collections::HashMap<TaskId, Vec<TaskEvent>> =
        std::collections::HashMap::new();
    if !paired.is_empty() {
        for kind in [
            TaskEventKind::PrOverlap,
            TaskEventKind::PrPaths,
            TaskEventKind::PrLinked,
            TaskEventKind::PrRelinked,
            TaskEventKind::PrUnlinked,
        ] {
            for e in state.store.task_events_of_kind(&paired, kind).await? {
                history.entry(e.task_id).or_default().push(e);
            }
        }
        for events in history.values_mut() {
            events.sort_by_key(|x| (x.at, x.id));
        }
    }
    let events_of = |t: TaskId| history.get(&t).cloned().unwrap_or_default();
    let mut long = Vec::new();
    for (a, number, o) in pairs {
        let mut all_flips: Vec<(OffsetDateTime, bool)> =
            flips(events_of(a.id), o.task.id, number, o.pr)
                .chain(flips(events_of(o.task.id), a.id, o.pr, number))
                .collect();
        all_flips.sort_by_key(|(at, _)| *at);
        // No start recorded for this pair (an overlap from before Axle tracked them): no card.
        if !all_flips.iter().any(|(_, start)| *start) {
            continue;
        }
        // The episode starts at the first start after the latest stop. A stop with no start
        // after it while the PRs still overlap was one that did not end the reservations
        // (a link or unlink of another PR in a stack): count from it.
        let since = match all_flips.iter().rposition(|(_, start)| !start) {
            None => all_flips[0].0,
            Some(i) => {
                all_flips[i + 1..]
                    .iter()
                    .find(|(_, start)| *start)
                    .unwrap_or(&all_flips[i])
                    .0
            }
        };
        if escalated(all, a.project_id, Need::PrOverlap, since, now) {
            long.push((a, number, o, since));
        }
    }
    long.sort_by_key(|(a, _, _, since)| (*since, a.id));
    // Both tasks' PRs of every card, in one read.
    let card_tasks: Vec<TaskId> = long
        .iter()
        .flat_map(|(a, _, o, _)| [a.id, o.task.id])
        .collect();
    if !card_tasks.is_empty() {
        labels.task_prs(&card_tasks).await?;
    }
    let mut cards = Vec::with_capacity(long.len());
    for (a, number, o, since) in long {
        let pr =
            |n: Option<i64>| n.map_or_else(|| "an open PR".to_string(), |n| format!("PR #{n}"));
        let (mine, theirs) = (pr(number), pr(o.pr));
        let mut files: Vec<String> = o
            .mine
            .iter()
            .take(OVERLAP_FILES)
            .map(|f| peer_line(f, 80))
            .collect();
        if o.mine.len() > OVERLAP_FILES {
            files.push(format!("and {} more", o.mine.len() - OVERLAP_FILES));
        }
        let mine_pr = crate::store::current_pr(&labels.task_prs(&[a.id]).await?).cloned();
        let theirs_pr = crate::store::current_pr(&labels.task_prs(&[o.task.id]).await?).cloned();
        let overlap_fp = fingerprint(&[
            &number.unwrap_or_default().to_string(),
            mine_pr
                .as_ref()
                .and_then(|p| p.head_sha.as_deref())
                .unwrap_or_default(),
            &o.pr.unwrap_or_default().to_string(),
            theirs_pr
                .as_ref()
                .and_then(|p| p.head_sha.as_deref())
                .unwrap_or_default(),
        ]);
        let url = mine_pr.map(|p| p.url);
        cards.push(NeedCard {
            merge: None,
            spec_change: None,
            question: None,
            need: Need::PrOverlap,
            class: Need::PrOverlap.class(),
            aspect: "blocked",
            title: format!("{mine} and {theirs} change the same files"),
            href: format!("/ui/tasks/{}", a.id),
            project: Some(labels.project(a.project_id)),
            agent: None,
            task_title: None,
            preview: Some(format!(
                "{mine} (\"{}\") and {theirs} (\"{}\") have changed the same files for {}: {}",
                peer_line(&a.title, TITLE_CUT),
                peer_line(&o.task.title, TITLE_CUT),
                waited(now, since),
                files.join(", ")
            )),
            plan_html: None,
            plan_only: false,
            plan_model: None,
            plan_specs: Vec::new(),
            plan_order: None,
            waited: waited(now, since),
            since: since.format(&Rfc3339).unwrap_or_default(),
            task_id: None,
            plan_id: None,
            plan_auto: None,
            message_id: None,
            importance: "high",
            options: Vec::new(),
            reply: None,
            reply_task: Some(o.task.id.to_string()),
            request_head: None,
            request_version: None,
            pr_url: url,
            autonomy_project: None,
            stall: None,
            handoff_id: None,
            app_checklist: None,
            config: None,
            key: format!("pr-overlap:{}:{}", a.id, o.task.id),
            fingerprint: overlap_fp,
            about: Some(a.id),
            also_unblocks: Vec::new(),
            stall_line: None,
            lost_work: None,
            subject: None,
            priority: Some(if o.task.priority.rank() > a.priority.rank() {
                o.task.priority
            } else {
                a.priority
            }),
        });
    }
    Ok(cards)
}

/// The "GitHub App settings" cards: what the last check of the App's settings found
/// missing (`service::github_app_sync`), split by who can act (`github_app::audience`). The
/// server admin gets one card for the App's own settings (permissions, events, webhook),
/// linked to its **Permissions & events** page; each installation bound in this scope gets
/// its own card, linked to its settings page, where its admin accepts. Each card's
/// fingerprint is what it lists, so dismissing one leaves the others; all go away when a
/// check finds the App in sync.
async fn github_app_needs(state: &AppState, now: OffsetDateTime) -> Vec<NeedCard> {
    use super::github_app::{app_checklist, audience, bound_installations, installation_checklist};
    let Some(drift) = state.app_drift.drift() else {
        return Vec::new();
    };
    let r = &drift.report;
    let bound = if r.installations.is_empty() {
        Vec::new()
    } else {
        bound_installations(state).await
    };
    let aud = audience(r, state.instance_admin, &bound);
    let card = |title: String, href: String, key: String, sig: String, list| NeedCard {
        merge: None,
        spec_change: None,
        question: None,
        need: Need::GithubApp,
        class: Need::GithubApp.class(),
        aspect: "blocked",
        title,
        href,
        project: None,
        agent: None,
        task_title: None,
        preview: None,
        plan_html: None,
        plan_only: false,
        plan_model: None,
        plan_specs: Vec::new(),
        plan_order: None,
        waited: waited(now, drift.since),
        since: drift.since.format(&Rfc3339).unwrap_or_default(),
        task_id: None,
        plan_id: None,
        plan_auto: None,
        message_id: None,
        importance: "high",
        options: Vec::new(),
        reply: None,
        reply_task: None,
        request_head: None,
        request_version: None,
        pr_url: None,
        autonomy_project: None,
        stall: None,
        handoff_id: None,
        app_checklist: Some(list),
        config: None,
        key,
        fingerprint: fingerprint(&[&sig]),
        about: None,
        also_unblocks: Vec::new(),
        stall_line: None,
        lost_work: None,
        subject: None,
        priority: None,
    };
    let mut cards = Vec::new();
    if aud.app {
        let missing = r.diff.webhook.len() + r.diff.permissions.len() + r.diff.events.len();
        cards.push(card(
            format!(
                "GitHub App {} is missing {missing} setting{}",
                r.slug,
                if missing == 1 { "" } else { "s" }
            ),
            r.permissions_url.clone(),
            format!("github-app:{}", r.app_id),
            r.app_signature(),
            app_checklist(r),
        ));
    }
    for i in aud.installations {
        cards.push(card(
            format!(
                "Installation on {} needs to accept new permissions",
                i.account
            ),
            i.url.clone(),
            format!("github-app:{}:installation:{}", r.app_id, i.id),
            i.signature(),
            installation_checklist(i),
        ));
    }
    cards
}

/// "Config change" cards, one per open change a config file made to a gated setting or the
/// lock list, oldest first; then "Config file refused" cards, one per config file whose
/// newest version was refused. The open changes and the refusals are one read each; the
/// layers in force (for the commit and the last good version) come from the settings cache.
async fn config_needs(
    state: &AppState,
    labels: &Labels<'_>,
    pending: &[PendingChange],
    now: OffsetDateTime,
) -> StoreResult<Vec<NeedCard>> {
    use super::settings::{file_error, pending_row};
    let refused = state.store.refused_config_snapshots().await?;
    if pending.is_empty() && refused.is_empty() {
        return Ok(Vec::new());
    }
    let live = state.store.live_config_snapshots().await?;
    // The Settings page of a layer: its project's, or your defaults.
    let settings = |p: Option<ProjectId>| {
        format!(
            "/ui/settings?scope={}",
            p.map_or_else(|| "user".to_string(), |p| p.to_string())
        )
    };
    let card = |need: Need,
                project: Option<ProjectId>,
                title: String,
                href: String,
                at: OffsetDateTime,
                id: uuid::Uuid,
                config: ConfigCard| NeedCard {
        merge: None,
        spec_change: None,
        question: None,
        need,
        class: need.class(),
        aspect: if need == Need::ConfigChange {
            "plan-submitted"
        } else {
            "blocked"
        },
        title,
        href,
        project: project.map(|p| labels.project(p)),
        agent: None,
        task_title: None,
        preview: None,
        plan_html: None,
        plan_only: false,
        plan_model: None,
        plan_specs: Vec::new(),
        plan_order: None,
        waited: waited(now, at),
        since: at.format(&Rfc3339).unwrap_or_default(),
        task_id: None,
        plan_id: None,
        plan_auto: None,
        message_id: None,
        importance: "high",
        options: Vec::new(),
        reply: None,
        reply_task: None,
        request_head: None,
        request_version: None,
        pr_url: None,
        autonomy_project: None,
        stall: None,
        handoff_id: None,
        app_checklist: None,
        config: Some(config),
        key: format!("{}:{id}", need.key()),
        fingerprint: fingerprint(&[&id.to_string()]),
        about: None,
        also_unblocks: Vec::new(),
        stall_line: None,
        lost_work: None,
        subject: None,
        priority: None,
    };
    let mut cards = Vec::new();
    for c in pending {
        let Some((project, key, row)) = pending_row(c, &live) else {
            continue;
        };
        let (title, href) = if row.registry {
            (
                key.to_string(),
                format!("/ui/engine/registry#pending-{}", c.id),
            )
        } else if c.kind == "lock" {
            (
                "Locked settings".to_string(),
                format!("{}#config-files", settings(project)),
            )
        } else if c.kind == "sources" || c.kind == "context" {
            let what = if c.kind == "sources" {
                "Agent context sources"
            } else {
                "Agent context sources and skills turned off"
            };
            // Decided on the card itself, like a source install.
            (what.to_string(), "/ui/".to_string())
        } else {
            (
                key.to_string(),
                format!("{}#setting-{key}", settings(project)),
            )
        };
        cards.push(card(
            Need::ConfigChange,
            project,
            title,
            href,
            c.created_at,
            c.id,
            ConfigCard::Change(row, key.to_string()),
        ));
    }
    for f in &refused {
        let Some((project, e)) = file_error(f, &live) else {
            continue;
        };
        cards.push(card(
            Need::ConfigRefused,
            project,
            e.head.trim_end_matches(':').to_string(),
            format!("{}#config-files", settings(project)),
            f.created_at,
            f.id,
            ConfigCard::Refused(e),
        ));
    }
    Ok(cards)
}

/// "Event sink stopped" cards, one per sink approval switched off by failed deliveries: a
/// `stopped` approval of the `event-sink` an active registry lists now, at its version and
/// checksum (the filter delivery uses), with a delivery row. A stopped approval of an older
/// version, superseded by a newer approval, shows nothing. One read of the approvals; the
/// rest only when one is stopped.
async fn sink_needs(
    state: &AppState,
    labels: &Labels<'_>,
    now: OffsetDateTime,
) -> StoreResult<Vec<NeedCard>> {
    let mut projects: Vec<uuid::Uuid> = state
        .store
        .all_extension_approvals()
        .await?
        .into_iter()
        .filter(|a| a.state == "stopped")
        .map(|a| a.project_id)
        .collect();
    if projects.is_empty() {
        return Ok(Vec::new());
    }
    projects.sort_unstable();
    projects.dedup();
    let mut stopped = Vec::new();
    for project in projects {
        stopped.extend(
            crate::service::registry::packs::approved_in(
                &*state.store,
                ProjectId::from(project),
                "event-sink",
                "stopped",
            )
            .await?
            .into_iter()
            .map(|(_, a)| a),
        );
    }
    let sinks = state.store.event_sinks().await?;
    let mut cards = Vec::new();
    for a in &stopped {
        let Some(sink) = sinks.iter().find(|s| {
            s.project_id == a.project_id && s.registry_id == a.registry_id && s.name == a.name
        }) else {
            continue;
        };
        let project = ProjectId::from(a.project_id);
        let id = format!("{}:{}:{}", a.project_id, a.registry_id, a.name);
        cards.push(NeedCard {
            merge: None,
            spec_change: None,
            question: None,
            need: Need::SinkStopped,
            class: Need::SinkStopped.class(),
            aspect: "blocked",
            title: a.name.clone(),
            href: "/ui/engine/registry".into(),
            project: Some(labels.project(project)),
            agent: None,
            task_title: None,
            preview: Some(format!(
                "Stopped after {} failed deliveries in a row{}. Nothing more is sent until you approve it again on the Registry tab; it resumes from the first event not delivered.",
                crate::service::event_sinks::MAX_FAILURES,
                sink.last_error
                    .as_deref()
                    .map(|e| format!(" (last error: {e})"))
                    .unwrap_or_default()
            )),
            plan_html: None,
            plan_only: false,
            plan_model: None,
            plan_specs: Vec::new(),
            plan_order: None,
            waited: waited(now, a.updated_at),
            since: a.updated_at.format(&Rfc3339).unwrap_or_default(),
            task_id: None,
            plan_id: None,
            plan_auto: None,
            message_id: None,
            importance: "high",
            options: Vec::new(),
            reply: None,
            reply_task: None,
            request_head: None,
            request_version: None,
            pr_url: None,
            autonomy_project: None,
            stall: None,
            handoff_id: None,
            app_checklist: None,
            config: None,
            key: format!("{}:{id}", Need::SinkStopped.key()),
            // A later stop of the same sink is a new card, even after a dismissal.
            fingerprint: fingerprint(&[&id, &a.updated_at.unix_timestamp().to_string()]),
            about: None,
            also_unblocks: Vec::new(),
            stall_line: None,
            lost_work: None,
            subject: None,
            priority: None,
        });
    }
    Ok(cards)
}

/// "Review cap reached" cards: open tasks whose open PR has as many review rounds as its
/// project's `review.max_rounds`, or more, or reached the re-check ceiling
/// (`ReviewMarks::ceiling_reached`). Derived on each read, so a card shows once per PR
/// and goes away when the cap is raised above the count, requests are turned off, the PR
/// closes or merges, or the task ends. Oldest first. Then "Review round needed" cards: open
/// PRs under the cap whose head needs a round Axle could not request (no write token), until
/// Codex reviews it. Neither card is shown when `review.request_as = none`.
async fn review_cap_needs(
    state: &AppState,
    labels: &mut Labels<'_>,
    all: &settings::AllEffective,
    now: OffsetDateTime,
) -> StoreResult<Vec<NeedCard>> {
    let mut capped = Vec::new();
    let mut wanted = Vec::new();
    let prs: Vec<_> = state
        .store
        .reviewed_open_prs()
        .await?
        .into_iter()
        .filter(|pr| labels.wants(pr.task_id))
        .collect();
    // The PRs' tasks from the unfinished-status lists Needs you reads anyway (only Open is
    // extra), not one read per PR: a done or cancelled task's PR is no card.
    let mut live: std::collections::HashMap<TaskId, Task> = std::collections::HashMap::new();
    if !prs.is_empty() {
        for status in [
            TaskStatus::Requested,
            TaskStatus::Open,
            TaskStatus::Planning,
            TaskStatus::Claimed,
            TaskStatus::Blocked,
            TaskStatus::Review,
            TaskStatus::Delivering,
        ] {
            live.extend(
                labels
                    .tasks_in(status)
                    .await?
                    .into_iter()
                    .map(|t| (t.id, t)),
            );
        }
    }
    for pr in prs {
        let Some(task) = live.get(&pr.task_id).cloned() else {
            continue;
        };
        let effective = all.get(Some(task.project_id));
        if effective.review_request_as() == "none" {
            continue;
        }
        let cap = effective.review_max_rounds();
        let at = pr.checked_at.unwrap_or(task.updated_at);
        if pr.review_marks.capped(pr.review_rounds, cap) {
            capped.push((task, pr, cap, at));
        } else if let Some(head) = pr.head_sha.as_deref()
            && pr
                .review_marks
                .wanted_head
                .as_deref()
                .is_some_and(|w| w.eq_ignore_ascii_case(head))
            && !pr.review_marks.codex_reviewed(head)
        {
            wanted.push((task, pr, cap, at));
        }
    }
    wanted.sort_by_key(|(t, _, _, at)| (*at, t.id));
    capped.sort_by_key(|(t, _, _, at)| (*at, t.id));
    let mut cards = Vec::with_capacity(capped.len());
    for (t, pr, cap, at) in capped {
        let number = pr.number.unwrap_or_default();
        cards.push(NeedCard {
            merge: None,
            spec_change: None,
            question: None,
            need: Need::ReviewCap,
            class: Need::ReviewCap.class(),
            aspect: "review",
            title: t.title.clone(),
            href: format!("/ui/tasks/{}", t.id),
            project: Some(labels.project(t.project_id)),
            agent: match t.owner_agent_id {
                Some(a) => Some(labels.agent_label(a).await?),
                None => None,
            },
            task_title: None,
            preview: Some(
                if pr.review_rounds >= cap && pr.review_marks.next_counted() {
                    format!(
                        "{} of {cap} review rounds on PR #{number}",
                        pr.review_rounds
                    )
                } else {
                    format!(
                        "Re-check ceiling reached on PR #{number}: {} reviews, {} of {cap} counted \
                     rounds",
                        pr.review_marks.codex_commits.len(),
                        pr.review_rounds
                    )
                },
            ),
            plan_html: None,
            plan_only: false,
            plan_model: None,
            plan_specs: Vec::new(),
            plan_order: None,
            waited: waited(now, at),
            since: at.format(&Rfc3339).unwrap_or_default(),
            task_id: None,
            plan_id: None,
            plan_auto: None,
            message_id: None,
            importance: "high",
            options: Vec::new(),
            reply: None,
            reply_task: None,
            request_head: None,
            request_version: None,
            pr_url: Some(pr.url.clone()),
            autonomy_project: None,
            stall: None,
            handoff_id: None,
            app_checklist: None,
            config: None,
            key: format!("review-cap:{}", t.id),
            fingerprint: fingerprint(&[&number.to_string(), &pr.review_rounds.to_string()]),
            about: Some(t.id),
            also_unblocks: Vec::new(),
            stall_line: None,
            lost_work: None,
            subject: None,
            priority: Some(t.priority),
        });
    }
    for (t, pr, cap, at) in wanted {
        let number = pr.number.unwrap_or_default();
        let head = pr.head_sha.clone().unwrap_or_default();
        let short = &head[..head.len().min(7)];
        // shortcut: next_counted() only knows clean rounds; a re-check after an all-rejected
        // round still reads "round N of cap" here, covered by axl-9e6838b1.
        let counted = pr.review_marks.next_counted();
        let ask = crate::service::delivery::review_rounds::RoundAsk {
            round: pr.review_rounds + i64::from(counted),
            counted,
        };
        cards.push(NeedCard {
            merge: None,
            spec_change: None,
            question: None,
            need: Need::ReviewRound,
            class: Need::ReviewRound.class(),
            aspect: "review",
            title: t.title.clone(),
            href: format!("/ui/tasks/{}", t.id),
            project: Some(labels.project(t.project_id)),
            agent: match t.owner_agent_id {
                Some(a) => Some(labels.agent_label(a).await?),
                None => None,
            },
            task_title: None,
            preview: Some(format!(
                "Review {} needed on PR #{number} at {short}: no write token, \
                 so Axle cannot post the review request",
                ask.label(cap)
            )),
            plan_html: None,
            plan_only: false,
            plan_model: None,
            plan_specs: Vec::new(),
            plan_order: None,
            waited: waited(now, at),
            since: at.format(&Rfc3339).unwrap_or_default(),
            task_id: None,
            plan_id: None,
            plan_auto: None,
            message_id: None,
            importance: "high",
            options: Vec::new(),
            reply: None,
            reply_task: None,
            request_head: None,
            request_version: None,
            pr_url: Some(pr.url.clone()),
            autonomy_project: None,
            stall: None,
            handoff_id: None,
            app_checklist: None,
            config: None,
            key: format!("review-round:{}", t.id),
            fingerprint: fingerprint(&[&number.to_string(), &head]),
            about: Some(t.id),
            also_unblocks: Vec::new(),
            stall_line: None,
            lost_work: None,
            subject: None,
            priority: Some(t.priority),
        });
    }
    Ok(cards)
}

/// "Stalled" cards: open delegations and claimed tasks with no activity for their project's
/// `work.stall_minutes`, not dismissed since, the longest-quiet first. Derived on each read,
/// like the review-cap card; the preview says what went quiet and for how long.
fn busy_silent_since(
    state: TurnState,
    last_tool: OffsetDateTime,
    turn_state_at: Option<OffsetDateTime>,
    autonomy: bool,
    delegated: bool,
    now: OffsetDateTime,
    threshold_minutes: u32,
) -> Option<OffsetDateTime> {
    if !autonomy || delegated || state != TurnState::Busy {
        return None;
    }
    let since = last_tool.max(turn_state_at.unwrap_or(last_tool));
    (since + Duration::minutes(threshold_minutes.into()) <= now).then_some(since)
}

async fn busy_silence_needs(
    state: &AppState,
    labels: &mut Labels<'_>,
    all: &settings::AllEffective,
    now: OffsetDateTime,
) -> StoreResult<Vec<NeedCard>> {
    let held = state
        .store
        .list_tasks(&TaskFilter {
            status: Some(TaskStatus::Claimed),
            ..TaskFilter::default()
        })
        .await?;
    let live = state
        .store
        .list_live_sessions(now - time::Duration::minutes(30))
        .await?;
    let delegations = state.store.open_delegations(now).await?;
    let delegated: std::collections::HashSet<_> =
        delegations.into_iter().map(|d| d.session_id).collect();
    let sessions: std::collections::HashMap<_, _> =
        live.into_iter().map(|(_, s)| (s.id, s)).collect();
    let mut cards = Vec::new();
    for task in held {
        let Some(session_id) = task.owner_session_id else {
            continue;
        };
        let Some(session) = sessions.get(&session_id) else {
            continue;
        };
        let threshold = all.get(Some(task.project_id)).autonomy();
        let Some(silent_since) = busy_silent_since(
            session.turn_state,
            session.last_tool_call_at,
            session.turn_state_at,
            threshold.mode != "off",
            delegated.contains(&session_id),
            now,
            threshold.busy_minutes,
        ) else {
            continue;
        };
        let agent = match task.owner_agent_id {
            Some(a) => Some(labels.agent_label(a).await?),
            None => None,
        };
        cards.push(NeedCard {
            merge: None,
            spec_change: None,
            question: None,
            need: Need::BusySilence, class: Need::BusySilence.class(), aspect: "stale", title: task.title.clone(),
            href: format!("/ui/tasks/{}", task.id), project: Some(labels.project(task.project_id)),
            agent, task_title: None,
            preview: Some(format!("Session remains busy but has made no tool call for {} minutes. This is informational; autonomy will continue its normal nudge policy.", threshold.busy_minutes)),
            plan_html: None, plan_only: false, plan_model: None, plan_specs: Vec::new(), plan_order: None,
            waited: waited(now, silent_since), since: silent_since.format(&Rfc3339).unwrap_or_default(),
            task_id: Some(task.id.to_string()), plan_id: None, plan_auto: None, message_id: None, importance: "normal",
            options: Vec::new(), reply: None, reply_task: None, request_head: None, request_version: None,
            pr_url: None, autonomy_project: None, stall: None, stall_line: None, lost_work: None,
            handoff_id: None, app_checklist: None, config: None, priority: Some(task.priority), also_unblocks: Vec::new(),
            subject: None, key: format!("busy-silence:{}", task.id),
            fingerprint: fingerprint(&[&silent_since.format(&Rfc3339).unwrap_or_default()]), about: Some(task.id),
        });
    }
    Ok(cards)
}

async fn stalled_needs(
    state: &AppState,
    labels: &mut Labels<'_>,
    all: &settings::AllEffective,
    now: OffsetDateTime,
) -> StoreResult<Vec<NeedCard>> {
    use crate::service::stalls::stalls_among;
    use crate::store::StallKind;
    let mut cards = Vec::new();
    let claimed = labels.tasks_in(TaskStatus::Claimed).await?;
    for st in stalls_among(&*state.store, all, now, claimed).await? {
        let quiet = format!(
            "No activity for {} (stall after {}m)",
            waited(now, st.since),
            st.minutes
        );
        let (title, href, agent, preview, task_title) = match (&st.delegation, &st.task) {
            (Some(d), task) => {
                let mut what = vec!["Subagent".to_string()];
                if let Some(k) = &d.subagent_type {
                    what.push(peer_line(k, 40));
                }
                if let Some(tool) = &d.last_tool {
                    what.push(format!("last tool {}", peer_line(tool, 40)));
                }
                let title = match peer_line(&d.description, TITLE_CUT) {
                    t if t.is_empty() => "(no description)".to_string(),
                    t => t,
                };
                let href = match d.task_id {
                    Some(t) => format!("/ui/tasks/{t}#delegation-{}", d.id),
                    None => "/ui/".to_string(),
                };
                (
                    title,
                    href,
                    Some(labels.agent_label(d.agent_id).await?),
                    format!("{} · {quiet}", what.join(", ")),
                    task.as_ref()
                        .map(|t| format!("task {}", peer_line(&t.title, TITLE_CUT))),
                )
            }
            (None, Some(t)) => (
                t.title.clone(),
                format!("/ui/tasks/{}", t.id),
                match t.owner_agent_id {
                    Some(a) => Some(labels.agent_label(a).await?),
                    None => None,
                },
                format!("Claimed task · {quiet}"),
                None,
            ),
            (None, None) => continue,
        };
        cards.push(NeedCard {
            merge: None,
            spec_change: None,
            question: None,
            need: Need::Stalled,
            class: Need::Stalled.class(),
            aspect: "stale",
            title,
            href,
            project: st.project.map(|p| labels.project(p)),
            agent,
            task_title,
            preview: Some(preview),
            plan_html: None,
            plan_only: false,
            plan_model: None,
            plan_specs: Vec::new(),
            plan_order: None,
            waited: waited(now, st.since),
            since: st.since.format(&Rfc3339).unwrap_or_default(),
            task_id: None,
            plan_id: None,
            plan_auto: None,
            message_id: None,
            importance: "high",
            options: Vec::new(),
            reply: None,
            reply_task: None,
            request_head: None,
            request_version: None,
            pr_url: None,
            autonomy_project: None,
            stall: Some(StallCard {
                kind: st.kind.as_str(),
                id: st.id.to_string(),
                can_redispatch: st.kind == StallKind::Delegation,
            }),
            handoff_id: None,
            app_checklist: None,
            config: None,
            key: format!("stalled:{}:{}", st.kind.as_str(), st.id),
            fingerprint: fingerprint(&[&st.since.format(&Rfc3339).unwrap_or_default()]),
            about: st.task.as_ref().map(|t| t.id),
            also_unblocks: Vec::new(),
            stall_line: None,
            lost_work: match (&st.delegation, &st.task) {
                (None, Some(t)) => lost_work(state, t.id).await?,
                _ => None,
            },
            subject: None,
            priority: st
                .task
                .as_ref()
                .filter(|_| st.delegation.is_none())
                .map(|t| t.priority),
        });
    }
    Ok(cards)
}

/// "Stale holder" cards: a held task whose holder's agent made no tool call for its project's
/// `work.stall_minutes` and `needs_you.escalate_after_hours`, read as the `lifecycle-stalls` job reads it
/// (`stalls::holders_among`): a blocked task not waiting on the human (that one is "Blocked on
/// you"), or a review or delivering task whose PR conflicts or fails CI. The longest-quiet
/// first. Release is the human's force release; the line says what Axle will do on its own.
async fn stale_holder_needs(
    state: &AppState,
    labels: &mut Labels<'_>,
    all: &settings::AllEffective,
    now: OffsetDateTime,
) -> StoreResult<Vec<NeedCard>> {
    use crate::service::stalls::{holders_among, unpushed_workspace};
    let mut held = Vec::new();
    for status in [
        TaskStatus::Blocked,
        TaskStatus::Review,
        TaskStatus::Delivering,
    ] {
        held.extend(labels.tasks_in(status).await?.into_iter().filter(|t| {
            t.owner_session_id.is_some()
                && t.block.as_ref().and_then(|b| b.waiting_on.as_ref()) != Some(&WaitingOn::Human)
        }));
    }
    let mut cards = Vec::new();
    // Quiet for `work.stall_minutes`, and for the problem grace like every agent-side card.
    let keep = |h: &crate::service::stalls::StaleHolder| {
        let quiet = now - h.quiet_since;
        quiet >= Duration::minutes(all.get(Some(h.task.project_id)).stall_minutes())
            && escalated(
                all,
                h.task.project_id,
                Need::StaleHolder,
                h.quiet_since,
                now,
            )
            && (h.task.status == TaskStatus::Blocked || h.pr_needs_work())
    };
    let ids: Vec<TaskId> = held.iter().map(|t| t.id).collect();
    let prs = if ids.is_empty() {
        Vec::new()
    } else {
        labels.task_prs(&ids).await?
    };
    for h in holders_among(&*state.store, held, &prs, keep).await? {
        let settings = all.get(Some(h.task.project_id));
        let quiet = now - h.quiet_since;
        let t = &h.task;
        let ws = if h.unpushed {
            unpushed_workspace(&*state.store, t.id, Some(false)).await?
        } else {
            None
        };
        let waits_on = t.block.as_ref().and_then(|b| b.waiting_on.as_ref());
        let line = match (waits_on.and_then(WaitingOn::task), &ws) {
            (Some(on), _) => format!(
                "Waits on task {}: never auto-released.",
                peer_line(
                    &labels
                        .task_title(on)
                        .await?
                        .unwrap_or_else(|| on.to_string()),
                    TITLE_CUT
                )
            ),
            (None, Some(w)) => format!(
                "Held: unpushed work on {}. Axle does not release it; push it from there, or \
                 release it yourself.",
                w.host
            ),
            (None, None) => release_countdown(settings.stall_release_hours(), quiet),
        };
        let why = match t.status {
            TaskStatus::Blocked => "Blocked task".to_string(),
            s => format!(
                "{} task, its PR {}",
                if s == TaskStatus::Review {
                    "Review"
                } else {
                    "Delivering"
                },
                if h.pr
                    .as_ref()
                    .is_some_and(|p| p.ci_state == crate::domain::CiState::Failing)
                {
                    "fails CI"
                } else {
                    "conflicts with its base"
                }
            ),
        };
        let since = h.quiet_since.format(&Rfc3339).unwrap_or_default();
        cards.push(NeedCard {
            merge: None,
            spec_change: None,
            question: None,
            need: Need::StaleHolder,
            class: Need::StaleHolder.class(),
            aspect: "stale",
            title: t.title.clone(),
            href: format!("/ui/tasks/{}", t.id),
            project: Some(labels.project(t.project_id)),
            agent: match t.owner_agent_id {
                Some(a) => Some(labels.agent_label(a).await?),
                None => None,
            },
            task_title: None,
            preview: Some(format!(
                "{why} · no tool call from its holder for {}",
                waited(now, h.quiet_since)
            )),
            plan_html: None,
            plan_only: false,
            plan_model: None,
            plan_specs: Vec::new(),
            plan_order: None,
            waited: waited(now, h.quiet_since),
            since: since.clone(),
            task_id: None,
            plan_id: None,
            plan_auto: None,
            message_id: None,
            importance: "high",
            options: Vec::new(),
            reply: None,
            reply_task: None,
            request_head: None,
            request_version: None,
            pr_url: h.pr.as_ref().map(|p| p.url.clone()),
            autonomy_project: None,
            stall: Some(StallCard {
                kind: "task",
                id: t.id.to_string(),
                can_redispatch: false,
            }),
            handoff_id: None,
            app_checklist: None,
            config: None,
            key: format!("stale-holder:{}", t.id),
            fingerprint: fingerprint(&[&since, t.status.as_str()]),
            about: Some(t.id),
            also_unblocks: Vec::new(),
            stall_line: Some(line),
            lost_work: ws.map(|w| format!("{}:{}", w.host, w.path)),
            subject: None,
            priority: Some(t.priority),
        });
    }
    Ok(cards)
}

/// Where `task`'s work is (`host:path`) when releasing it would leave that work behind.
async fn lost_work(state: &AppState, task: TaskId) -> StoreResult<Option<String>> {
    Ok(
        crate::service::stalls::unpushed_workspace(&*state.store, task, None)
            .await?
            .map(|w| format!("{}:{}", w.host, w.path)),
    )
}

/// When Axle releases a quiet holder's task on its own, under `work.stall_release_hours =
/// hours` after `quiet` without a tool call: "Auto-releases in 5 h", or that it is off.
fn release_countdown(hours: u32, quiet: Duration) -> String {
    if hours == 0 {
        return "Auto-release is off (work.stall_release_hours is 0): release it yourself."
            .to_string();
    }
    let left = Duration::hours(i64::from(hours)) - quiet;
    if left <= Duration::ZERO {
        return "Auto-release is due: Axle releases it at its next check (every 10 minutes)."
            .to_string();
    }
    // Whole hours, rounded up: "in 1 h" until the last minute.
    let h = (left.whole_seconds() + 3599) / 3600;
    format!("Auto-releases in {h} h (work.stall_release_hours is {hours}).")
}

/// "Handoff ready" cards: a saved session handoff whose reset is the human's (no pane
/// driver): type `/clear` in that session. Oldest first; Cancel handoff is the action.
async fn handoff_needs(
    state: &AppState,
    labels: &mut Labels<'_>,
    now: OffsetDateTime,
) -> StoreResult<Vec<NeedCard>> {
    use crate::domain::HandoffState;
    use crate::service::handoff::text::{needs_you_loaded, needs_you_ready};
    let mut ready = state
        .store
        .list_handoffs(&crate::store::HandoffQuery {
            states: vec![HandoffState::AwaitingClear],
            limit: 100,
            ..Default::default()
        })
        .await?;
    ready.reverse();
    let runtime = if ready.is_empty() {
        Vec::new()
    } else {
        state
            .store
            .session_runtime(&ready.iter().map(|h| h.session_id).collect::<Vec<_>>())
            .await?
    };
    let mut cards = Vec::with_capacity(ready.len());
    for h in ready {
        let agent = labels.agent_label(h.agent_id).await?;
        let (harness, host) = labels.agent_parts(h.agent_id).await?;
        let pane = runtime
            .iter()
            .find(|r| r.session_id == h.session_id)
            .and_then(|r| Some((r.driver?, r.pane_id.as_deref()?)));
        let since_at = h.reset_at.unwrap_or(h.updated_at);
        cards.push(NeedCard {
            merge: None,
            spec_change: None,
            question: None,
            need: Need::HandoffReady,
            class: Need::HandoffReady.class(),
            aspect: "plan-submitted",
            title: needs_you_ready(&harness, &host, pane),
            href: "/ui/".to_string(),
            project: Some(labels.project(h.project_id)),
            agent: Some(agent),
            task_title: None,
            preview: Some(
                "Axle loads the handoff in the new session and asks it to continue.".to_string(),
            ),
            plan_html: None,
            plan_only: false,
            plan_model: None,
            plan_specs: Vec::new(),
            plan_order: None,
            waited: waited(now, since_at),
            since: since_at.format(&Rfc3339).unwrap_or_default(),
            task_id: None,
            plan_id: None,
            plan_auto: None,
            message_id: None,
            importance: "high",
            options: Vec::new(),
            reply: None,
            reply_task: None,
            request_head: None,
            request_version: None,
            pr_url: None,
            stall: None,
            handoff_id: Some(h.id.to_string()),
            app_checklist: None,
            config: None,
            key: format!("handoff-ready:{}", h.id),
            fingerprint: fingerprint(&[&h.id.to_string()]),
            about: None,
            also_unblocks: Vec::new(),
            stall_line: None,
            lost_work: None,
            subject: None,
            priority: None,
            autonomy_project: None,
        });
    }
    let loaded = state
        .store
        .list_handoffs(&crate::store::HandoffQuery {
            states: vec![HandoffState::Consumed],
            limit: 100,
            ..Default::default()
        })
        .await?;
    // One batch for every loaded handoff, not a few reads each.
    let waiting = state.handoff.loaded_waiting_many(&loaded).await?;
    for (h, waiting) in loaded.into_iter().zip(waiting).rev() {
        if !waiting {
            continue;
        }
        let agent = labels.agent_label(h.agent_id).await?;
        let (harness, host) = labels.agent_parts(h.agent_id).await?;
        let since_at = h.consumed_at.unwrap_or(h.updated_at);
        cards.push(NeedCard {
            merge: None,
            spec_change: None,
            question: None,
            need: Need::HandoffLoaded,
            class: Need::HandoffLoaded.class(),
            aspect: "plan-submitted",
            title: needs_you_loaded(&harness, &host),
            href: format!("/ui/handoffs/{}", h.id),
            project: Some(labels.project(h.project_id)),
            agent: Some(agent),
            task_title: None,
            preview: Some(
                "The new session has the handoff but no prompt reached it to continue.".to_string(),
            ),
            plan_html: None,
            plan_only: false,
            plan_model: None,
            plan_specs: Vec::new(),
            plan_order: None,
            waited: waited(now, since_at),
            since: since_at.format(&Rfc3339).unwrap_or_default(),
            task_id: None,
            plan_id: None,
            plan_auto: None,
            message_id: None,
            importance: "normal",
            options: Vec::new(),
            reply: None,
            reply_task: None,
            request_head: None,
            request_version: None,
            pr_url: None,
            autonomy_project: None,
            stall: None,
            handoff_id: Some(h.id.to_string()),
            app_checklist: None,
            config: None,
            key: format!("handoff-loaded:{}", h.id),
            fingerprint: fingerprint(&[&h.id.to_string()]),
            about: None,
            also_unblocks: Vec::new(),
            stall_line: None,
            lost_work: None,
            subject: None,
            priority: None,
        });
    }
    Ok(cards)
}

/// "Blocked on you" cards: blocked tasks waiting on the human, longest-blocked first. The
/// preview is what would unblock the task (else why it is blocked); the card's reply box posts
/// into the task's thread.
async fn blocked_on_you(
    state: &AppState,
    labels: &mut Labels<'_>,
    now: OffsetDateTime,
) -> StoreResult<Vec<NeedCard>> {
    let all_settings = settings::all_effective(&*state.store).await?;
    let mut blocked: Vec<(Task, OffsetDateTime)> = labels
        .tasks_in(TaskStatus::Blocked)
        .await?
        .into_iter()
        .filter_map(|t| {
            let b = t.block.as_ref()?;
            if b.waiting_on != Some(WaitingOn::Human) {
                return None;
            }
            let at = b.since.unwrap_or(t.updated_at);
            Some((t, at))
        })
        .collect();
    blocked.sort_by_key(|(_, at)| *at);
    // Every blocked task's newest `blocked` event in one read.
    let ids: Vec<TaskId> = blocked.iter().map(|(t, _)| t.id).collect();
    let mut last_blocked: std::collections::HashMap<TaskId, crate::domain::TaskEvent> =
        if ids.is_empty() {
            std::collections::HashMap::new()
        } else {
            state
                .store
                .latest_task_events(&ids, crate::domain::TaskEventKind::Blocked)
                .await?
                .into_iter()
                .map(|e| (e.task_id, e))
                .collect()
        };
    let mut cards = Vec::with_capacity(blocked.len());
    for (t, at) in blocked {
        let agent = match t.owner_agent_id {
            Some(a) => Some(labels.agent_label(a).await?),
            None => None,
        };
        let block = t.block.as_ref().expect("filtered on its block");
        let stopped = autonomy_stop(state, last_blocked.remove(&t.id));
        let preview = match (&stopped, &block.unblock) {
            (Some(text), _) => text.clone(),
            (None, Some(u)) => format!("Needs: {}", clip(u)),
            (None, None) => clip(&block.reason),
        };
        let need = if stopped.is_some() {
            Need::NoProgress
        } else {
            Need::BlockedOnYou
        };
        cards.push(NeedCard {
            merge: None,
            spec_change: None,
            question: block.ask.as_ref().map(|ask| {
                let stale_at = block.question_since.and_then(|since| {
                    all_settings
                        .get(Some(t.project_id))
                        .question_stale_days()
                        .map(|days| since + time::Duration::days(days))
                });
                HumanQuestion {
                    ask: ask.clone(),
                    options: block.options.clone(),
                    revision: block.question_revision,
                    stale_at: stale_at.and_then(|at| at.format(&Rfc3339).ok()),
                    stale: stale_at.is_some_and(|at| now >= at),
                }
            }),
            need,
            class: Class::Decision,
            aspect: "blocked",
            title: t.title.clone(),
            href: format!("/ui/tasks/{}#blocked", t.id),
            project: Some(labels.project(t.project_id)),
            agent,
            task_title: None,
            preview: Some(preview),
            plan_html: None,
            plan_only: false,
            plan_model: None,
            plan_specs: Vec::new(),
            plan_order: None,
            waited: waited(now, at),
            since: at.format(&Rfc3339).unwrap_or_default(),
            task_id: None,
            plan_id: None,
            plan_auto: None,
            message_id: None,
            importance: "high",
            options: Vec::new(),
            reply: None,
            reply_task: Some(t.id.to_string()),
            request_head: None,
            request_version: None,
            pr_url: None,
            autonomy_project: stopped.as_ref().map(|_| t.project_id.to_string()),
            stall: None,
            handoff_id: None,
            app_checklist: None,
            config: None,
            key: format!("{}:{}", need.key(), t.id),
            fingerprint: fingerprint(&[
                &block.reason,
                &at.format(&Rfc3339).unwrap_or_default(),
                &block.question_revision.to_string(),
                block.ask.as_deref().unwrap_or_default(),
            ]),
            about: Some(t.id),
            also_unblocks: Vec::new(),
            stall_line: Some("Waits on you: never auto-released.".to_string()),
            // Only No progress cards offer Release.
            lost_work: if stopped.is_some() {
                lost_work(state, t.id).await?
            } else {
                None
            },
            subject: Some(t.id),
            priority: Some(t.priority),
        });
    }
    cards.sort_by_key(|card| !card.question.as_ref().is_some_and(|q| q.stale));
    Ok(cards)
}

/// "Waiting on agents" cards, one per project (from the autonomy snapshot): "N tasks waiting
/// on agents" with why no agent is offered them, and Wake now. The fingerprint is the count
/// and the reason, so a hide holds until either changes.
async fn waiting_needs(
    state: &AppState,
    labels: &mut Labels<'_>,
    now: OffsetDateTime,
) -> StoreResult<Vec<NeedCard>> {
    let snap = state.autonomy.current_snapshot().await?;
    let mut cards = Vec::new();
    for w in &snap.waiting {
        cards.push(NeedCard {
            merge: None,
            spec_change: None,
            question: None,
            need: Need::WaitingOnAgents,
            class: Need::WaitingOnAgents.class(),
            aspect: "blocked",
            title: format!(
                "{} task{} waiting on agents",
                w.count,
                if w.count == 1 { "" } else { "s" }
            ),
            href: format!("/ui/projects/{}#autonomy", w.project),
            project: Some(labels.project(w.project)),
            agent: None,
            task_title: None,
            preview: Some(format!(
                "Why no wake: {}. Autonomy offers them again once that clears; Wake now offers them to a \
                 free agent at once, past the usage and build caps.",
                w.reason
            )),
            plan_html: None,
            plan_only: false,
            plan_model: None,
            plan_specs: Vec::new(),
            plan_order: None,
            waited: waited(now, w.since),
            since: w.since.format(&Rfc3339).unwrap_or_default(),
            task_id: None,
            plan_id: None,
            plan_auto: None,
            message_id: None,
            importance: "normal",
            options: Vec::new(),
            reply: None,
            reply_task: None,
            request_head: None,
            request_version: None,
            pr_url: None,
            autonomy_project: Some(w.project.to_string()),
            stall: None,
            handoff_id: None,
            app_checklist: None,
            config: None,
            key: format!("waiting-on-agents:{}", w.project),
            fingerprint: fingerprint(&[&w.count.to_string(), &w.reason]),
            about: None,
            also_unblocks: Vec::new(),
            stall_line: None,
            lost_work: None,
            subject: None,
            priority: None,
        });
    }
    Ok(cards)
}

/// A Needs you card about the fleet: Axle's own words, no agent, no task actions.
#[allow(clippy::too_many_arguments)]
fn fleet_card(
    need: Need,
    title: String,
    href: String,
    project: Option<ProjectLabel>,
    preview: String,
    since_at: OffsetDateTime,
    now: OffsetDateTime,
    key: String,
    fingerprint_of: &[&str],
    about: Option<TaskId>,
) -> NeedCard {
    NeedCard {
        merge: None,
        spec_change: None,
        question: None,
        need,
        class: need.class(),
        aspect: "blocked",
        title,
        href,
        project,
        agent: None,
        task_title: None,
        preview: Some(preview),
        plan_html: None,
        plan_only: false,
        plan_model: None,
        plan_specs: Vec::new(),
        plan_order: None,
        waited: waited(now, since_at),
        since: since_at.format(&Rfc3339).unwrap_or_default(),
        task_id: None,
        plan_id: None,
        plan_auto: None,
        message_id: None,
        importance: "normal",
        options: Vec::new(),
        reply: None,
        reply_task: None,
        request_head: None,
        request_version: None,
        pr_url: None,
        autonomy_project: None,
        stall: None,
        handoff_id: None,
        app_checklist: None,
        config: None,
        key,
        fingerprint: fingerprint(fingerprint_of),
        about,
        also_unblocks: Vec::new(),
        stall_line: None,
        lost_work: None,
        subject: None,
        priority: None,
    }
}

/// Most recent runs the fleet cards look at for failures.
const FLEET_RUNS: u32 = 500;
/// Most live runs the fleet cards read.
const LIVE_RUNS: u32 = 10_000;

/// The fleet's cards (plan §8): a run that failed, timed out or was lost after its last
/// retry and is still its task's newest run (Retry); a run queued past its project's
/// `fleet.unclaimed_alert_minutes`, with why no node takes it; a node harness that needs
/// signing in (one per node and harness); a node offline while runs wait.
async fn fleet_needs(
    state: &AppState,
    labels: &mut Labels<'_>,
    all: &settings::AllEffective,
    now: OffsetDateTime,
) -> StoreResult<Vec<NeedCard>> {
    use crate::service::fleet_credentials::{VaultBindings, harness_ready};
    use crate::store::{NodeStatus, RunFilter, RunStatus, run_short};
    use crate::ui::fleet::{harness_name, run_state, unclaimed_reason};
    // Removed nodes too: a run queued or failed after the last node was removed still
    // needs its card.
    let every = state.store.fleet_nodes().await?;
    // Every live run, apart from the newest runs below, so a long-waiting queued run is never
    // pushed out by newer ones; also read with no node, so a run queued before any node was
    // enrolled still says it waits.
    // shortcut: at most LIVE_RUNS live runs are read; page them if a fleet ever queues more.
    let live = state
        .store
        .fleet_runs(&RunFilter {
            live_only: true,
            limit: LIVE_RUNS,
            ..RunFilter::default()
        })
        .await?;
    // No node was ever enrolled and nothing waits: the fleet is not in use.
    if every.is_empty() && live.is_empty() {
        return Ok(Vec::new());
    }
    let nodes: Vec<_> = every
        .into_iter()
        .filter(|n| n.status != NodeStatus::Removed)
        .collect();
    let vault = VaultBindings::usable(&*state.store, now, state.config.secret_key.as_ref()).await?;
    // The newest runs, for failures.
    let runs = state
        .store
        .fleet_runs(&RunFilter {
            limit: FLEET_RUNS,
            ..RunFilter::default()
        })
        .await?;
    let ids: Vec<TaskId> = runs.iter().chain(&live).map(|r| r.task_id).collect();
    labels.prefetch_titles(&ids).await?;
    let mut cards = Vec::new();
    // Newest first: the first run seen of a task is its newest.
    let mut seen = std::collections::HashSet::new();
    for r in &runs {
        if !seen.insert(r.task_id) {
            continue;
        }
        if !matches!(
            r.status,
            RunStatus::Failed | RunStatus::TimedOut | RunStatus::Lost
        ) {
            continue;
        }
        let Some(task) = state.store.get_task(r.task_id).await? else {
            continue;
        };
        if matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled) {
            continue;
        }
        let (_, words) = run_state(r.status);
        let at = r.ended_at.unwrap_or(r.queued_at);
        let why = r
            .error
            .clone()
            .map(|e| clip(&e))
            .unwrap_or_else(|| words.to_string());
        cards.push(fleet_card(
            Need::RunFailed,
            task.title.clone(),
            format!("/ui/runs/{}", r.id),
            Some(labels.project(r.project_id)),
            format!(
                "{words} on {} ({}), attempt {}: {why}. Retry queues the task on the fleet again.",
                r.node_name.as_deref().unwrap_or("no node"),
                harness_name(&r.harness),
                r.attempt
            ),
            at,
            now,
            format!("run-failed:{}", r.id),
            &[&r.id.to_string()],
            Some(r.task_id),
        ));
    }
    let queued: Vec<_> = live
        .iter()
        .filter(|r| r.status == RunStatus::Queued)
        .collect();
    for r in &queued {
        let alert = Duration::minutes(i64::from(
            all.get(Some(r.project_id)).fleet_unclaimed_alert_minutes(),
        ));
        if now - r.queued_at < alert {
            continue;
        }
        let reason = unclaimed_reason(r, &nodes, &vault, now);
        let title = labels.task_title(r.task_id).await?.unwrap_or_default();
        cards.push(fleet_card(
            Need::RunUnclaimed,
            title,
            format!("/ui/runs/{}", r.id),
            Some(labels.project(r.project_id)),
            format!("{} has waited for a node: {reason}.", run_short(r.id)),
            r.queued_at,
            now,
            format!("run-unclaimed:{}", r.id),
            &[&reason],
            Some(r.task_id),
        ));
    }
    for n in &nodes {
        // A harness on a vault API key runs without a sign-in, so it needs no card.
        for h in n
            .harnesses
            .iter()
            .filter(|h| !harness_ready(n.id, h, &vault))
        {
            let login = match h.name.as_str() {
                "claude-code" => "claude auth login",
                "codex" => "codex login",
                other => other,
            };
            let harness = harness_name(&h.name);
            // A Kubernetes node cannot sign in: it runs only on a vault API key.
            let (title, href, preview) = if n.is_k8s() {
                (
                    format!("Bind an API key for {harness} on {}", n.name),
                    "/ui/fleet#fleet-credentials".to_string(),
                    format!(
                        "{} is a Kubernetes node and cannot sign in: bind a vault API key for \
                         {harness} to it in Provider API credentials; until then it runs \
                         nothing with {harness}.",
                        n.name
                    ),
                )
            } else {
                (
                    format!("Sign in to {harness} on {}", n.name),
                    "/ui/fleet".to_string(),
                    format!(
                        "Run `{login}` on {} as the user the node runs as; until then it runs \
                         nothing with {harness}.",
                        n.name
                    ),
                )
            };
            cards.push(fleet_card(
                Need::NodeNeedsLogin,
                title,
                href,
                None,
                preview,
                n.last_heartbeat_at.unwrap_or(n.created_at),
                now,
                format!("node-login:{}:{}", n.id, h.name),
                &[&h.version],
                None,
            ));
        }
        if !queued.is_empty() && !n.online(now) {
            let at = n.last_heartbeat_at.unwrap_or(n.created_at);
            cards.push(fleet_card(
                Need::NodeOffline,
                format!("{} is offline", n.name),
                "/ui/fleet".to_string(),
                None,
                format!(
                    "{} run{} wait{} for a node. Start `axl node run` (or its service) on {},                      or remove the node on the Fleet page.",
                    queued.len(),
                    if queued.len() == 1 { "" } else { "s" },
                    if queued.len() == 1 { "s" } else { "" },
                    n.name
                ),
                at,
                now,
                format!("node-offline:{}", n.id),
                &[&at.format(&Rfc3339).unwrap_or_default()],
                None,
            ));
        }
    }
    Ok(cards)
}

/// "No progress" cards for planning and claimed tasks autonomy nudged
/// `work.autonomy_max_nudges` times without progress (nothing is blocked: autonomy keeps
/// nudging them). Same actions as the blocked kind: reply, release, turn off.
async fn planning_stops(
    state: &AppState,
    labels: &mut Labels<'_>,
    now: OffsetDateTime,
) -> StoreResult<Vec<NeedCard>> {
    let mut cards = Vec::new();
    // From the published status snapshot: no autonomy store call while it is current.
    let snap = state.autonomy.current_snapshot().await?;
    let all_settings = settings::all_effective(&*state.store).await?;
    for n in &snap.stopped_planning {
        let agent = match n.owner_agent {
            Some(a) => Some(labels.agent_label(a).await?),
            None => None,
        };
        let question = state.store.get_task(n.task).await?.and_then(|task| {
            let block = task.block?;
            let ask = block.ask?;
            let stale_at = block.question_since.and_then(|since| {
                all_settings
                    .get(Some(task.project_id))
                    .question_stale_days()
                    .map(|days| since + time::Duration::days(days))
            });
            Some(HumanQuestion {
                ask,
                options: block.options,
                revision: block.question_revision,
                stale_at: stale_at.and_then(|at| at.format(&Rfc3339).ok()),
                stale: stale_at.is_some_and(|at| now >= at),
            })
        });
        let at = n.next_at.unwrap_or(n.updated_at);
        cards.push(NeedCard {
            merge: None,
            spec_change: None,
            question,
            need: Need::NoProgress,
            class: Need::NoProgress.class(),
            aspect: "planning",
            title: n.title.clone(),
            href: format!("/ui/tasks/{}", n.task),
            project: Some(labels.project(n.project)),
            agent,
            task_title: None,
            preview: Some(format!(
                "Axle nudged this task {} time{} with no plan submitted, status change, \
                 declared paths or push to its PR. Autonomy keeps nudging it, at most hourly; \
                 reply in its thread to steer the agent.",
                n.nudge,
                if n.nudge == 1 { "" } else { "s" }
            )),
            plan_html: None,
            plan_only: false,
            plan_model: None,
            plan_specs: Vec::new(),
            plan_order: None,
            waited: waited(now, at),
            since: at.format(&Rfc3339).unwrap_or_default(),
            task_id: None,
            plan_id: None,
            plan_auto: None,
            message_id: None,
            importance: "high",
            options: Vec::new(),
            reply: None,
            reply_task: Some(n.task.to_string()),
            request_head: None,
            request_version: None,
            pr_url: None,
            autonomy_project: Some(n.project.to_string()),
            stall: None,
            handoff_id: None,
            app_checklist: None,
            config: None,
            key: format!("no-progress:{}", n.task),
            fingerprint: fingerprint(&[
                &n.nudge.to_string(),
                &at.format(&Rfc3339).unwrap_or_default(),
            ]),
            about: Some(n.task),
            also_unblocks: Vec::new(),
            stall_line: None,
            lost_work: lost_work(state, n.task).await?,
            subject: Some(n.task),
            priority: Some(n.priority),
        });
    }
    Ok(cards)
}

/// "Keeps being released" cards: backlog tasks whose newest `backlogged` event has the
/// reason `fruitless` (`service::wake::fruitless`), with the last release note (agent text).
async fn keeps_releasing(
    state: &AppState,
    labels: &mut Labels<'_>,
    now: OffsetDateTime,
) -> StoreResult<Vec<NeedCard>> {
    let backlog = labels.tasks_in(TaskStatus::Backlog).await?;
    if backlog.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<TaskId> = backlog.iter().map(|t| t.id).collect();
    let mut parked: std::collections::HashMap<TaskId, crate::domain::TaskEvent> = state
        .store
        .latest_task_events(&ids, crate::domain::TaskEventKind::Backlogged)
        .await?
        .into_iter()
        .filter(|e| {
            e.payload
                .as_ref()
                .and_then(|p| p.get("reason"))
                .and_then(|r| r.as_str())
                == Some("fruitless")
        })
        .map(|e| (e.task_id, e))
        .collect();
    let mut cards = Vec::new();
    for t in backlog {
        let Some(e) = parked.remove(&t.id) else {
            continue;
        };
        let p = e.payload.unwrap_or_default();
        let cycles = p.get("cycles").and_then(|c| c.as_u64()).unwrap_or(0);
        let note = p
            .get("last_note")
            .and_then(|n| n.as_str())
            .map_or_else(|| "none".to_string(), clip);
        cards.push(NeedCard {
            merge: None,
            spec_change: None,
            question: None,
            need: Need::KeepsReleasing,
            class: Need::KeepsReleasing.class(),
            aspect: "backlog",
            title: t.title.clone(),
            href: format!("/ui/tasks/{}", t.id),
            project: Some(labels.project(t.project_id)),
            agent: None,
            task_title: None,
            preview: Some(format!(
                "Released {cycles} time{} with no work. Last note: {note}",
                if cycles == 1 { "" } else { "s" }
            )),
            plan_html: None,
            plan_only: false,
            plan_model: None,
            plan_specs: Vec::new(),
            plan_order: None,
            waited: waited(now, e.at),
            since: e.at.format(&Rfc3339).unwrap_or_default(),
            task_id: None,
            plan_id: None,
            plan_auto: None,
            message_id: None,
            importance: "high",
            options: Vec::new(),
            reply: None,
            reply_task: Some(t.id.to_string()),
            request_head: None,
            request_version: None,
            pr_url: None,
            autonomy_project: None,
            stall: None,
            handoff_id: None,
            app_checklist: None,
            config: None,
            key: format!("keeps-releasing:{}", t.id),
            fingerprint: fingerprint(&[&e.id.to_string()]),
            about: Some(t.id),
            also_unblocks: Vec::new(),
            stall_line: None,
            lost_work: None,
            subject: Some(t.id),
            priority: Some(t.priority),
        });
    }
    Ok(cards)
}

/// When autonomy blocked a task (its newest `blocked` event, `last_blocked`, says `by:
/// autonomy`): "Axle nudged this task 3 times since 10:12 with no status change, declared
/// paths or push to its PR. Autonomy stopped for this task." Axle's own words, not the
/// agent's.
fn autonomy_stop(
    state: &AppState,
    last_blocked: Option<crate::domain::TaskEvent>,
) -> Option<String> {
    let p = last_blocked?
        .payload
        .filter(|p| p.get("by").and_then(|b| b.as_str()) == Some("autonomy"))?;
    let nudges = p.get("nudges").and_then(|n| n.as_u64()).unwrap_or(0);
    let since = p
        .get("since")
        .and_then(|s| s.as_str())
        .and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok())
        .map(|t| {
            let t = t.to_offset(state.clock.local_offset(t));
            format!(" since {:02}:{:02}", t.hour(), t.minute())
        })
        .unwrap_or_default();
    Some(format!(
        "Axle nudged this task {nudges} time{}{since} with no status change, declared paths or \
         push to its PR. Autonomy stopped for this task.",
        if nudges == 1 { "" } else { "s" }
    ))
}

#[derive(Template)]
#[template(path = "_needs_you.html")]
pub(super) struct NeedsFragment<'a> {
    pub(super) needs: &'a Needs,
}

impl<'a> NeedsFragment<'a> {
    /// The strip's summary as every tab receives it: counts only, the same for every viewer
    /// (the rows, with their forms and token, load per viewer when it opens).
    pub(super) fn summary(needs: &'a Needs) -> Self {
        Self { needs }
    }
}

/// The strip's rows, loaded when it opens.
#[derive(Template)]
#[template(path = "_needs_rows.html")]
struct NeedsRows {
    csrf: Option<String>,
    needs: Needs,
    back: String,
    /// Where a row's "See the steps" opens: the Needs you page.
    needs_href: String,
}

/// The page the strip is on, from htmx's `HX-Current-URL`: its forms send the human back
/// there (the overview or the board, the default). The board keeps the project scope its
/// URL chose, so the remembered scope does not replace it after an action.
fn strip_back(headers: &axum::http::HeaderMap) -> String {
    let url = headers
        .get("hx-current-url")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let path = url
        .split_once("://")
        .map_or(url, |(_, rest)| rest.find('/').map_or("", |i| &rest[i..]));
    let path = path.split('#').next().unwrap_or_default();
    let (page, query) = path.split_once('?').unwrap_or((path, ""));
    if page == "/ui/" || page == "/ui" {
        return "/ui/".into();
    }
    let project = serde_urlencoded::from_str::<Vec<(String, String)>>(query)
        .unwrap_or_default()
        .into_iter()
        .find_map(|(k, v)| (k == "project").then_some(v));
    page_back("/ui/board", project.as_deref())
}

/// `page` with the project scope its URL chose (`None`: none; blank: All projects), as
/// the `back` its card forms send.
fn page_back(page: &str, project: Option<&str>) -> String {
    match project {
        None => page.into(),
        Some(p) => format!(
            "{page}?{}",
            serde_urlencoded::to_string([("project", p.trim())]).unwrap_or_default()
        ),
    }
}

/// `GET /ui/needs-you/rows`: the strip's rows, when it is first opened.
pub async fn needs_rows(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    headers: axum::http::HeaderMap,
) -> UiResult<Response> {
    let mut labels = Labels::load(&*state.store).await?;
    let needs = Needs::load(&state, &mut labels).await?;
    html(&NeedsRows {
        csrf: Some(session.csrf),
        needs,
        back: strip_back(&headers),
        needs_href: NEEDS_PAGE.into(),
    })
}

/// The full page's cards, grouped by kind: `/ui/needs`, and its live re-fetch.
#[derive(Template)]
#[template(path = "_needs_full.html")]
struct NeedsFullFragment {
    csrf: Option<String>,
    needs: Needs,
    /// The page with its scope, which its card forms send as `back`.
    back: String,
    /// The project key the page is scoped to (blank: All projects chosen explicitly; `None`:
    /// no scope at all), kept on its re-fetch.
    scope: Option<String>,
}

#[derive(Template)]
#[template(path = "needs.html")]
struct NeedsPage {
    shell: Shell,
    needs: Needs,
    /// The page with its scope, which its card forms send as `back`.
    back: String,
    /// The project key the page is scoped to (blank: All projects chosen explicitly; `None`:
    /// no scope at all), kept on its re-fetch.
    scope: Option<String>,
    /// The page with the scope it shows, All projects included (`?project=`): what its live
    /// counters are counted in, whatever scope is remembered later.
    counters_page: String,
}

/// The full page's own path, which its forms send as `back` (with `?project=` when scoped).
pub(super) const NEEDS_PAGE: &str = "/ui/needs";

#[derive(serde::Deserialize, Default)]
pub struct NeedsQuery {
    #[serde(default)]
    pub back: Option<String>,
    /// The full page's project scope, as a key (blank: All projects).
    #[serde(default)]
    pub project: Option<String>,
}

/// The region on its own, for a re-fetch: the strip's summary (the default; its rows come
/// from `/ui/needs-you/rows`), or the grouped cards for the full page (`back=/ui/needs`).
pub async fn needs_fragment(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    axum::extract::Query(q): axum::extract::Query<NeedsQuery>,
) -> UiResult<Response> {
    let csrf = Some(session.csrf);
    match q.back.as_deref() {
        Some(NEEDS_PAGE) => {
            let mut labels = Labels::load(&*state.store).await?;
            let needs = Needs::load(&state, &mut labels).await?;
            let scope = q.project.map(|p| p.trim().to_string());
            let needs = match scope.as_deref() {
                Some(key) if !key.is_empty() => needs.in_project(key),
                _ => needs,
            };
            html(&NeedsFullFragment {
                csrf,
                needs,
                back: page_back(NEEDS_PAGE, scope.as_deref()),
                scope,
            })
        }
        // The strip: its summary only, from the shared counts; the rows load when it opens.
        _ => Ok(axum::response::IntoResponse::into_response((
            [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
            super::transport::snapshot(&state).await?.strip.clone(),
        ))),
    }
}

#[derive(serde::Deserialize, Default)]
pub struct NeedsPageQuery {
    /// A project id or key; blank is All projects. Absent: the remembered scope.
    #[serde(default)]
    project: Option<String>,
}

/// `GET /ui/needs`: everything waiting on the human as full cards (plan text, reply boxes,
/// every action), grouped by kind; in a project scope, that project's cards and those about
/// no project. The top bar's count stays every project's.
pub async fn needs_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    axum::extract::Query(q): axum::extract::Query<NeedsPageQuery>,
) -> UiResult<Response> {
    let project = super::nav::scoped_project(&state, &session, q.project).await?;
    // Scoped by the URL or the remembered project: the page's links and forms name it, so
    // an explicit `?project=` (blank too) is not replaced by the remembered one.
    let scoped = project.is_some();
    let scope = super::views::board_filter(
        &*state.store,
        &super::views::BoardQuery {
            project,
            expand: None,
            priority: None,
        },
    )
    .await?;
    let mut labels = Labels::load(&*state.store).await?;
    let mut needs = Needs::load(&state, &mut labels).await?;
    let shell = if session.partial {
        Shell::content_only(&session, Nav::Needs)
    } else {
        // The Chat tab's count from the shared snapshot when it is fresh, with no read of
        // its own; otherwise the live stream's first pulse fills it.
        let chat_unread = state
            .ui
            .pulse
            .fresh(&state)
            .map_or(0, |s| s.pulse.chat_unread);
        let pulse = super::views::pulse_with(&state, &mut labels, needs.len(), chat_unread).await?;
        Shell::with_pulse(&session, Nav::Needs, pulse)
    };
    let scope_key = scope.map(|p| p.key).unwrap_or_default();
    if !scope_key.is_empty() {
        needs = needs.in_project(&scope_key);
    }
    let counters_page = page_back(NEEDS_PAGE, Some(&scope_key));
    let scope = scoped.then_some(scope_key);
    html(&NeedsPage {
        shell,
        needs,
        back: page_back(NEEDS_PAGE, scope.as_deref()),
        scope,
        counters_page,
    })
}

/// "Approve spec change" cards: claimed tasks with an approved plan whose holder proposed new
/// specs that wait on the human, the oldest first.
async fn spec_changes(
    state: &AppState,
    labels: &mut Labels<'_>,
    now: OffsetDateTime,
) -> StoreResult<Vec<NeedCard>> {
    let claimed: Vec<Task> = labels
        .tasks_in(TaskStatus::Claimed)
        .await?
        .into_iter()
        .filter(|t| t.plan_state == PlanState::Approved)
        .collect();
    if claimed.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<TaskId> = claimed.iter().map(|t| t.id).collect();
    let proposed: std::collections::HashSet<TaskId> = state
        .store
        .latest_task_events(&ids, TaskEventKind::SpecChangeProposed)
        .await?
        .into_iter()
        .map(|e| e.task_id)
        .collect();
    let mut found = Vec::new();
    for t in claimed.into_iter().filter(|t| proposed.contains(&t.id)) {
        // shortcut: one history read per claimed task that ever proposed a spec change; fine
        // while those are few, add a kind-filtered read if they are not.
        let events = state.store.task_events(t.id).await?;
        if let Some(view) = spec_change_view(&events) {
            found.push((t, view));
        }
    }
    found.sort_by_key(|(_, v)| v.at);
    let mut cards = Vec::with_capacity(found.len());
    for (t, view) in found {
        let agent = match t.owner_agent_id {
            Some(a) => Some(labels.agent_label(a).await?),
            None => None,
        };
        let at = view.at;
        let fp = fingerprint(&[&view.proposal]);
        cards.push(NeedCard {
            merge: None,
            spec_change: Some(view),
            question: None,
            need: Need::ApproveSpecChange,
            class: Need::ApproveSpecChange.class(),
            aspect: "plan-submitted",
            title: t.title.clone(),
            href: format!("/ui/tasks/{}#spec-change", t.id),
            project: Some(labels.project(t.project_id)),
            agent,
            task_title: None,
            preview: None,
            plan_html: None,
            plan_only: false,
            plan_model: None,
            plan_specs: Vec::new(),
            plan_order: None,
            waited: waited(now, at),
            since: at.format(&Rfc3339).unwrap_or_default(),
            task_id: Some(t.id.to_string()),
            plan_id: None,
            plan_auto: None,
            message_id: None,
            importance: "high",
            options: Vec::new(),
            reply: None,
            reply_task: None,
            request_head: None,
            request_version: None,
            pr_url: None,
            autonomy_project: None,
            stall: None,
            handoff_id: None,
            app_checklist: None,
            config: None,
            key: format!("spec-change:{}", t.id),
            fingerprint: fp,
            about: Some(t.id),
            also_unblocks: Vec::new(),
            stall_line: None,
            lost_work: None,
            subject: Some(t.id),
            priority: Some(t.priority),
        });
    }
    Ok(cards)
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::Duration;
    use time::macros::datetime;

    fn with(rows: &[(&str, serde_json::Value)], project: bool) -> Effective {
        let rows: Vec<_> = rows
            .iter()
            .map(|(k, v)| crate::settings::StoredSetting {
                key: (*k).into(),
                value: v.clone(),
                updated_at: datetime!(2026-12-04 9:00 UTC),
                updated_by: "human".into(),
            })
            .collect();
        if project {
            Effective::resolve(&[], Some(&rows))
        } else {
            Effective::resolve(&rows, None)
        }
    }

    const DECISIONS: [Need; 13] = [
        Need::ApprovePlan,
        Need::WorkRequest,
        Need::BlockedOnYou,
        Need::NoProgress,
        Need::Reply,
        Need::HandoffReady,
        Need::HandoffLoaded,
        Need::ReviewCap,
        Need::RepeatedDequeue,
        Need::ReviewRound,
        Need::GithubApp,
        Need::WaitingOnAgents,
        Need::NoReleases,
    ];
    const PROBLEMS: [Need; 8] = [
        Need::CiFailing,
        Need::PrClosedUnmerged,
        Need::MergedElsewhere,
        Need::PrConflict,
        Need::PrOverlap,
        Need::Stalled,
        Need::StaleHolder,
        Need::Review,
    ];

    #[test]
    fn kinds_split_into_decisions_and_problems() {
        for n in DECISIONS {
            assert_eq!(n.class(), Class::Decision, "{}", n.key());
        }
        for n in PROBLEMS {
            assert_eq!(n.class(), Class::Problem, "{}", n.key());
        }
    }

    #[test]
    fn decisions_show_at_once_and_problems_wait_the_grace_period() {
        let d = Effective::defaults();
        for n in DECISIONS {
            assert_eq!(escalate_after(&d, n), Some(Duration::ZERO), "{}", n.key());
        }
        for n in [
            Need::CiFailing,
            Need::PrClosedUnmerged,
            Need::MergedElsewhere,
            Need::PrConflict,
            Need::PrOverlap,
            Need::Review,
        ] {
            assert_eq!(
                escalate_after(&d, n),
                Some(Duration::hours(6)),
                "{}",
                n.key()
            );
        }
        // Stalled: its stall trigger is its grace period.
        assert_eq!(escalate_after(&d, Need::Stalled), Some(Duration::ZERO));
        let two = with(
            &[("needs_you.escalate_after_hours", serde_json::json!(2))],
            true,
        );
        assert_eq!(
            escalate_after(&two, Need::CiFailing),
            Some(Duration::hours(2))
        );
        assert_eq!(
            escalate_after(&two, Need::PrConflict),
            Some(Duration::hours(2))
        );
        let zero = with(
            &[("needs_you.escalate_after_hours", serde_json::json!(0))],
            false,
        );
        for n in PROBLEMS {
            assert_eq!(
                escalate_after(&zero, n),
                Some(Duration::ZERO),
                "{}",
                n.key()
            );
        }
    }

    #[test]
    fn conflicts_use_their_own_setting_only_when_it_is_set() {
        let rows = [
            ("needs_you.escalate_after_hours", serde_json::json!(2)),
            ("needs_you.conflict_after_hours", serde_json::json!(9)),
        ];
        for project in [true, false] {
            let s = with(&rows, project);
            assert_eq!(
                escalate_after(&s, Need::PrConflict),
                Some(Duration::hours(9))
            );
            assert_eq!(
                escalate_after(&s, Need::PrOverlap),
                Some(Duration::hours(9))
            );
            assert_eq!(
                escalate_after(&s, Need::CiFailing),
                Some(Duration::hours(2))
            );
        }
        // 0 keeps its meaning for conflicts: never; and the escalate setting at 0 does not
        // bring them back.
        let never = with(
            &[
                ("needs_you.escalate_after_hours", serde_json::json!(0)),
                ("needs_you.conflict_after_hours", serde_json::json!(0)),
            ],
            true,
        );
        assert_eq!(escalate_after(&never, Need::PrConflict), None);
        assert_eq!(escalate_after(&never, Need::PrOverlap), None);
        assert_eq!(
            escalate_after(&never, Need::CiFailing),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn kinds_are_counted_in_words() {
        assert_eq!(Need::ApprovePlan.count_label(1), "1 plan");
        assert_eq!(Need::ApprovePlan.count_label(2), "2 plans");
        assert_eq!(Need::WorkRequest.count_label(3), "3 work requests");
        assert_eq!(Need::CiFailing.count_label(2), "2 CI failing");
        assert_eq!(Need::Reply.count_label(2), "2 replies");
    }

    #[test]
    fn busy_silence_hint_uses_later_activity_or_turn_start_and_clears() {
        let now = datetime!(2026-12-19 12:15 UTC);
        let tool = now - Duration::minutes(20);
        let busy = now - Duration::minutes(14);
        assert_eq!(
            busy_silent_since(TurnState::Busy, tool, Some(busy), true, false, now, 15),
            None
        );
        assert_eq!(
            busy_silent_since(
                TurnState::Busy,
                tool,
                Some(busy),
                true,
                false,
                now + Duration::minutes(1),
                15
            ),
            Some(busy)
        );
        assert_eq!(
            busy_silent_since(TurnState::Idle, tool, Some(busy), true, false, now, 15),
            None
        );
        assert_eq!(
            busy_silent_since(TurnState::Busy, tool, Some(busy), false, false, now, 15),
            None
        );
        assert_eq!(
            busy_silent_since(TurnState::Busy, tool, Some(busy), true, true, now, 15),
            None
        );
    }

    #[test]
    fn waits_read_in_the_largest_unit() {
        let now = datetime!(2026-11-27 9:00 UTC);
        assert_eq!(waited(now, now - Duration::seconds(5)), "5s");
        assert_eq!(waited(now, now - Duration::minutes(12)), "12m");
        assert_eq!(waited(now, now - Duration::hours(3)), "3h");
        assert_eq!(waited(now, now - Duration::days(2)), "2d");
    }
}
