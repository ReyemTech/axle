//! The settings registry: every key the server knows, with one type, a validator and a
//! built-in default, and how stored values resolve into the effective settings.
//!
//! Two layers sit over the defaults: the owner's defaults (`SettingScope::User`) and
//! per-project overrides (`SettingScope::Project`). A project override wins over the owner's
//! default, which wins over the built-in default. Unknown keys are rejected on write and
//! ignored on read, and so is a stored value the registry no longer accepts, so a tightened
//! validator can never make a page fail.

use std::fmt;
use std::sync::OnceLock;

use serde::Serialize;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;

use crate::domain::{Importance, PaneDriver, ProjectId, Severity};

/// Where a stored setting lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingScope {
    /// The owner's defaults.
    User,
    /// One project's overrides (stored by id, which a fold resolves to the survivor).
    Project(ProjectId),
}

impl SettingScope {
    /// The `scope` column value: `user` or the project id.
    pub fn db_key(&self) -> String {
        match self {
            Self::User => "user".to_string(),
            Self::Project(p) => p.to_string(),
        }
    }

    /// Reads a `scope` column value.
    pub fn from_db(s: &str) -> Result<Self, String> {
        if s == "user" {
            return Ok(Self::User);
        }
        s.parse::<ProjectId>()
            .map(Self::Project)
            .map_err(|e| format!("setting scope {s:?}: {e}"))
    }
}

impl fmt::Display for SettingScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.db_key())
    }
}

/// A stored setting row.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredSetting {
    pub key: String,
    pub value: Value,
    pub updated_at: OffsetDateTime,
    pub updated_by: String,
}

/// One recorded change. `value` `None` is a reset; `previous` `None` means the scope did not
/// set the key before.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingEvent {
    pub seq: i64,
    pub scope: SettingScope,
    pub key: String,
    pub value: Option<Value>,
    pub previous: Option<Value>,
    pub at: OffsetDateTime,
    pub by: String,
}

/// Which layer an effective value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Default,
    User,
    Project,
}

impl Source {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

/// A key's value type.
#[derive(Debug, Clone, Copy)]
pub enum Kind {
    Bool,
    /// An integer in `min..=max`.
    Int {
        min: i64,
        max: i64,
    },
    /// One of these strings.
    Choice(&'static [&'static str]),
    /// `{"page", "layout", "project"}`.
    DefaultView,
    /// `{"show", "currency"}`.
    UsageDisplay,
    /// `{"ranges": [{"start", "end"}], "human_mail_only"}`.
    QuietHours,
    /// A list of GitHub logins (`normalize_login`), at most `MAX_LOGINS`.
    Logins,
}

/// One registered key.
pub struct KeySpec {
    pub key: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    pub kind: Kind,
    /// Whether a project may override it. `false`: it is set in the owner's defaults only
    /// (where `/ui` lands and the theme are not about one project).
    pub per_project: bool,
    /// Whether this release acts on the key. The others are stored and shown, and take
    /// effect in a later release.
    pub enforced: bool,
    default: fn() -> Value,
}

impl fmt::Debug for KeySpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeySpec").field("key", &self.key).finish()
    }
}

/// Keys are unique, so a key names its spec.
impl PartialEq for KeySpec {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl KeySpec {
    pub fn default_value(&self) -> Value {
        (self.default)()
    }

    /// `v` in its canonical form, or why it is not a valid value for this key.
    pub fn validate(&self, v: &Value) -> Result<Value, String> {
        match self.kind {
            Kind::Bool => v
                .as_bool()
                .map(Value::Bool)
                .ok_or_else(|| "must be true or false".to_string()),
            Kind::Int { min, max } => match v.as_i64() {
                Some(n) if (min..=max).contains(&n) => Ok(json!(n)),
                _ => Err(format!("must be a whole number from {min} to {max}")),
            },
            Kind::Choice(options) => choice(v, options),
            Kind::DefaultView => default_view(v),
            Kind::UsageDisplay => usage_display(v),
            Kind::QuietHours => quiet_hours(v),
            Kind::Logins => logins(v),
        }
    }
}

pub const PAGES: &[&str] = &["board", "needs-you", "inbox", "tasks"];
pub const LAYOUTS: &[&str] = &["full", "compact"];
pub const THEMES: &[&str] = &["light", "dark", "system"];
/// `ui.board_delivery_layout`: one Shipping column, or one column per delivery stage.
pub const DELIVERY_LAYOUTS: &[&str] = &["single", "stages"];
pub const USAGE_SHOW: &[&str] = &["tokens", "cost", "both"];
/// The currencies costs can be shown in. The price table is in US dollars and the server
/// has no exchange rates, so this is only USD until it does.
pub const CURRENCIES: &[&str] = &["USD"];
pub const SEVERITIES: &[&str] = &["P1", "P2", "P3"];
/// `review.local_reviewer`: `auto` picks the other vendor first.
pub const LOCAL_REVIEWERS: &[&str] = &["auto", "codex", "claude"];
/// `review.source`: where a review round may come from.
pub const REVIEW_SOURCES: &[&str] = &["either", "github", "local"];
/// `delivery.auto_merge`: which clean pull requests the poller merges by itself.
pub const AUTO_MERGE_SCOPES: &[&str] = &["off", "docs_test_ci", "small", "all"];
/// `delivery.merge_method`: `auto` uses the repository's default, then what it allows.
pub const MERGE_METHODS: &[&str] = &["auto", "merge", "squash", "rebase"];
/// `delivery.update_branch`: how Axle brings a PR that is behind its base up to date. `auto`
/// rebases (the project's rule: rebase onto the base, never merge it in).
pub const UPDATE_BRANCH: &[&str] = &["auto", "rebase", "merge", "off"];
/// `delivery.native_auto_merge`: whether Axle turns on GitHub's own auto-merge.
pub const NATIVE_AUTO_MERGE: &[&str] = &["off", "auto"];
/// The most logins a `Kind::Logins` key holds.
pub const MAX_LOGINS: usize = 32;
pub const IMPORTANCES: &[&str] = &["normal", "high", "urgent"];
/// `work.autonomy`, each mode including the ones before it.
pub const AUTONOMY_MODES: &[&str] = &["off", "resume", "pickup", "chain"];
/// `handoff.driver`: the pane drivers a project allows (`none`: always ask the human).
pub const HANDOFF_DRIVERS: &[&str] = &["herdr", "tmux", "none"];
/// The most quiet-hours ranges a scope may set.
pub const MAX_QUIET_RANGES: usize = 8;
/// `done.auto_ack_days` when nothing sets it and `AXL_DONE_AUTO_ACK_DAYS` is unset.
pub const DEFAULT_AUTO_ACK_DAYS: u32 = 7;
/// The longest project key `ui.default_view` may name.
const MAX_PROJECT_KEY: usize = 300;

/// Every key, in the order the Settings page lists them.
pub static KEYS: [KeySpec; 46] = [
    KeySpec {
        key: "ui.default_view",
        label: "Default view",
        help: "Where /ui lands, the board's card layout when you have not picked one, and \
               which project it opens on.",
        kind: Kind::DefaultView,
        per_project: false,
        enforced: true,
        default: || json!({"page": "board", "layout": "full", "project": "all"}),
    },
    KeySpec {
        key: "ui.theme",
        label: "Theme",
        help: "Light, dark, or follow the system setting.",
        kind: Kind::Choice(THEMES),
        per_project: false,
        enforced: true,
        default: || json!("system"),
    },
    KeySpec {
        key: "ui.board_column_cap",
        label: "Board column cap",
        help: "Cards each board column shows before \"Show N more\" (the Done column has its \
               own limit; delivery stage columns show every card).",
        kind: Kind::Int { min: 4, max: 50 },
        per_project: true,
        enforced: true,
        default: || json!(12),
    },
    KeySpec {
        key: "ui.board_delivery_layout",
        label: "Board delivery layout",
        help: "Work in delivery on the board: one Shipping column between Review and Done, each \
               card tagged with what it waits on, or one column per delivery stage.",
        kind: Kind::Choice(DELIVERY_LAYOUTS),
        per_project: true,
        enforced: true,
        default: || json!("single"),
    },
    KeySpec {
        key: "ui.usage_display",
        label: "Usage display",
        help: "What a task's usage line shows: tokens, API-equivalent cost, or both.",
        kind: Kind::UsageDisplay,
        per_project: true,
        enforced: true,
        default: || json!({"show": "both", "currency": "USD"}),
    },
    KeySpec {
        key: "review.max_rounds",
        label: "Review rounds cap",
        help: "Most Codex review rounds on one pull request (each commit Codex reviewed; Axle \
               posts @codex review for each round after the first). At the cap Axle stops \
               asking, never auto-completes the task, and it goes to Needs you.",
        kind: Kind::Int { min: 1, max: 20 },
        per_project: true,
        enforced: true,
        default: || json!(5),
    },
    KeySpec {
        key: "review.blocking_severity",
        label: "Blocking severity",
        help: "Review findings at this severity or worse must be fixed before merge; agents file \
               the rest as follow-up subtasks.",
        kind: Kind::Choice(SEVERITIES),
        per_project: true,
        enforced: true,
        default: || json!("P2"),
    },
    KeySpec {
        key: "review.local",
        label: "Review locally before pushing",
        help: "Agents review their own diff locally before each push of a pull request branch \
               and fix what it finds, when the reviewer's subscription has headroom; \
               @codex review stays the final check.",
        kind: Kind::Bool,
        per_project: true,
        enforced: true,
        default: || json!(true),
    },
    KeySpec {
        key: "review.local_rounds",
        label: "Local review rounds",
        help: "Most local review rounds (a review run plus its fixes) before a push; agents \
               stop early once a round finds nothing at the blocking severity or worse. They \
               do not count toward the review rounds cap.",
        kind: Kind::Int { min: 1, max: 5 },
        per_project: true,
        enforced: true,
        default: || json!(2),
    },
    KeySpec {
        key: "review.local_reviewer",
        label: "Local reviewer",
        help: "Who reviews locally: auto uses the other vendor first (Codex for a Claude agent, \
               Claude for a Codex agent) and falls back to the agent's own; codex or claude \
               always uses that one.",
        kind: Kind::Choice(LOCAL_REVIEWERS),
        per_project: true,
        enforced: true,
        default: || json!("auto"),
    },
    KeySpec {
        key: "review.source",
        label: "Review source",
        help: "Where a review round that lets a pull request auto-merge may come from: a \
               review or Codex receipt on GitHub, Axle's local reviewer service, or either \
               (GitHub first, the local reviewer when none arrives in time).",
        kind: Kind::Choice(REVIEW_SOURCES),
        per_project: true,
        enforced: true,
        default: || json!("either"),
    },
    KeySpec {
        key: "review.min_rounds",
        label: "Reviewers needed to auto-merge",
        help: "Distinct qualifying reviewers (a GitHub App, or an account with write access \
               that did not author the pull request or its commits) whose review is on the \
               head, or on an earlier head with the identical diff, before Axle auto-merges.",
        kind: Kind::Int { min: 1, max: 5 },
        per_project: true,
        enforced: true,
        default: || json!(1),
    },
    KeySpec {
        key: "review.reviewers",
        label: "Trusted reviewers",
        help: "GitHub logins whose reviews count toward auto-merge. Empty: every qualifying \
               reviewer counts.",
        kind: Kind::Logins,
        per_project: true,
        enforced: true,
        default: || json!([]),
    },
    KeySpec {
        key: "review.check_apps",
        label: "Review check apps",
        help: "GitHub App slugs (or logins) whose successful check run or commit status on the \
               head counts as one review toward auto-merge, as a review would. Empty: checks \
               never count as reviews.",
        kind: Kind::Logins,
        per_project: true,
        enforced: true,
        default: || json!([]),
    },
    KeySpec {
        key: "review.github_wait_minutes",
        label: "Wait for a GitHub review",
        help: "Minutes after CI passes to wait for a review on GitHub before Axle's local \
               reviewer service is asked instead (review source either).",
        kind: Kind::Int { min: 5, max: 1440 },
        per_project: true,
        enforced: false,
        default: || json!(30),
    },
    KeySpec {
        key: "delivery.allow_ui_merge",
        label: "Merge from the UI",
        help: "Offer a Merge PR button on the task page; it merges only a ready pull request \
               (CI passing, mergeable and clean, no blocking findings, not a draft), or adds \
               it to the base branch's merge queue when the branch requires one.",
        kind: Kind::Bool,
        per_project: true,
        enforced: true,
        default: || json!(false),
    },
    KeySpec {
        key: "delivery.auto_complete",
        label: "Auto-complete tasks",
        help: "Complete a claimed task by itself once its pull request's head has green CI, a \
               review and no unresolved review threads, or once the pull request is merged \
               (a blocked task too); a later review with new findings before merge sends it \
               back to its agent.",
        kind: Kind::Bool,
        per_project: true,
        enforced: true,
        default: || json!(true),
    },
    KeySpec {
        key: "delivery.retarget_stacked",
        label: "Retarget stacked PRs after merge",
        help: "When a parent PR merges, change an open stacked child to target the parent's base branch if GitHub has not retargeted it already. Requires the write-capable GitHub merge token.",
        kind: Kind::Bool,
        per_project: true,
        enforced: true,
        default: || json!(true),
    },
    KeySpec {
        key: "delivery.auto_merge",
        label: "Auto-merge",
        help: "Merge a clean pull request without you: CI passing, enough qualifying reviews \
               on its head, every thread resolved, no change request, its stack parent \
               merged, and GitHub's own branch rules met. Only docs, tests and CI changes, \
               only small ones, or every pull request.",
        kind: Kind::Choice(AUTO_MERGE_SCOPES),
        per_project: true,
        enforced: true,
        default: || json!("off"),
    },
    KeySpec {
        key: "delivery.auto_merge_migrations",
        label: "Auto-merge database migrations",
        help: "Let auto-merge take a pull request that changes files under migrations/.",
        kind: Kind::Bool,
        per_project: true,
        enforced: true,
        default: || json!(false),
    },
    KeySpec {
        key: "delivery.merge_method",
        label: "Merge method",
        help: "How Axle merges: auto uses the repository's default method, then merge commit, \
               squash or rebase, whichever it allows; a fixed method the repository does not \
               allow stops the auto-merge instead.",
        kind: Kind::Choice(MERGE_METHODS),
        per_project: true,
        enforced: true,
        default: || json!("auto"),
    },
    KeySpec {
        key: "delivery.auto_merge_max_lines",
        label: "Small change limit",
        help: "Most changed lines (added plus deleted) a pull request may have to auto-merge \
               when auto-merge takes small changes.",
        kind: Kind::Int {
            min: 1,
            max: 100000,
        },
        per_project: true,
        enforced: true,
        default: || json!(200),
    },
    KeySpec {
        key: "delivery.update_branch",
        label: "Update branches behind their base",
        help: "When a pull request is ready except that GitHub requires it to be up to date with \
               its base, Axle asks GitHub to update it once per head: auto and rebase rebase \
               it onto the base, merge merges the base in, off leaves it to you. A conflict \
               goes back to the task's owner.",
        kind: Kind::Choice(UPDATE_BRANCH),
        per_project: true,
        enforced: true,
        default: || json!("auto"),
    },
    KeySpec {
        key: "delivery.native_auto_merge",
        label: "Use GitHub's auto-merge",
        help: "When a pull request is ready except for checks still running, and the repository \
               allows auto-merge, Axle turns on GitHub's own auto-merge with its merge method, \
               so GitHub merges it the moment the required checks pass. Not used with a merge \
               queue.",
        kind: Kind::Choice(NATIVE_AUTO_MERGE),
        per_project: true,
        enforced: true,
        default: || json!("off"),
    },
    KeySpec {
        key: "delivery.agent_identity",
        label: "Agent GitHub accounts",
        help: "GitHub logins your agents push or comment as. Their reviews never count toward \
               auto-merge (the pull request's author and commit authors never count either).",
        kind: Kind::Logins,
        per_project: true,
        enforced: true,
        default: || json!([]),
    },
    KeySpec {
        key: "work.auto_start_peer_requests",
        label: "Auto-start peer requests",
        help: "Work requests from other agents start without waiting for your approval.",
        kind: Kind::Bool,
        per_project: true,
        enforced: true,
        default: || json!(false),
    },
    KeySpec {
        key: "work.wake_on_new_task",
        label: "Wake agents for new tasks",
        help: "A new open task wakes every live session of the project's agents that may claim \
               it (busy ones when their turn ends); the first to claim it wins.",
        kind: Kind::Bool,
        per_project: true,
        enforced: true,
        default: || json!(true),
    },
    KeySpec {
        key: "work.quiet_hours",
        label: "Quiet hours",
        help: "Ranges in the server's local time with no wake-ups; optionally your own posts, \
               replies and decisions still wake agents.",
        kind: Kind::QuietHours,
        per_project: true,
        enforced: true,
        default: || json!({"ranges": [], "human_mail_only": false}),
    },
    KeySpec {
        key: "work.require_plan_default",
        label: "Plan first by default",
        help: "Tasks agents create without saying otherwise require a plan you approve before \
               work starts. Steps under a task whose plan you approved are covered by it.",
        kind: Kind::Bool,
        per_project: true,
        enforced: true,
        default: || json!(false),
    },
    KeySpec {
        key: "work.stall_minutes",
        label: "Stall after",
        help: "Minutes without activity before a subagent or a claimed task shows in Needs you \
               as stalled.",
        kind: Kind::Int { min: 5, max: 240 },
        per_project: true,
        enforced: true,
        default: || json!(30),
    },
    // ------------------------------------------------------------ autonomy
    KeySpec {
        key: "work.autonomy",
        label: "Autonomy",
        help: "Whether Axle keeps this project's agents working on their own: resume wakes an \
               idle agent holding an unfinished task and, after the nudges below with no \
               progress, hands the task to you; pick up also routes the next open task \
               (highest priority first) that has sat unclaimed to an idle agent holding \
               nothing; chain also hands an agent \
               the next task as soon as it finishes one. Limits, quiet hours, plans and review \
               caps still hold.",
        kind: Kind::Choice(AUTONOMY_MODES),
        per_project: true,
        enforced: true,
        default: || json!("off"),
    },
    KeySpec {
        key: "work.autonomy_idle_minutes",
        label: "Autonomy idle time",
        help: "Minutes an agent must be idle before autonomy nudges it or routes it a task; \
               also the unit the gap between nudges doubles from.",
        kind: Kind::Int { min: 5, max: 240 },
        per_project: true,
        enforced: true,
        default: || json!(15),
    },
    KeySpec {
        key: "work.autonomy_max_nudges",
        label: "Autonomy nudges before stopping",
        help: "Nudges without progress (a status change, declared paths or a push to its pull \
               request) before Axle stops and the task goes to Needs you.",
        kind: Kind::Int { min: 1, max: 10 },
        per_project: true,
        enforced: true,
        default: || json!(3),
    },
    KeySpec {
        key: "work.autonomy_limit_percent",
        label: "Autonomy stops at",
        help: "Percent of a subscription account's 5-hour or weekly limit at which autonomy \
               stops waking its sessions until that window resets, leaving the rest to you.",
        kind: Kind::Int { min: 50, max: 100 },
        per_project: true,
        enforced: true,
        default: || json!(80),
    },
    KeySpec {
        key: "work.autonomy_daily_budget",
        label: "Autonomy API budget",
        help: "US dollars of API-billed usage this project may spend a day (from midnight, \
               server time) before autonomy stops waking its API-key sessions. Subscription \
               sessions use the limit above instead.",
        kind: Kind::Int { min: 1, max: 10000 },
        per_project: true,
        enforced: true,
        default: || json!(20),
    },
    KeySpec {
        key: "work.autonomy_daily_budget_all",
        label: "Autonomy API budget, all projects",
        help: "US dollars of API-billed usage all projects together may spend a day before \
               autonomy stops waking any API-key session; 0 sets no such budget.",
        kind: Kind::Int {
            min: 0,
            max: 100000,
        },
        per_project: false,
        enforced: true,
        default: || json!(0),
    },
    KeySpec {
        key: "work.max_parallel_builds",
        label: "Parallel builds",
        help: "Most builds an agent should run at once on one machine (advisory).",
        kind: Kind::Int { min: 1, max: 16 },
        per_project: true,
        enforced: false,
        default: || json!(3),
    },
    KeySpec {
        key: "done.auto_ack_days",
        label: "Auto-ack done after",
        help: "Days before finished work leaves the Done column on its own; 0 turns it off.",
        kind: Kind::Int { min: 0, max: 90 },
        per_project: true,
        enforced: true,
        default: || json!(auto_ack_fallback().unwrap_or(DEFAULT_AUTO_ACK_DAYS)),
    },
    KeySpec {
        key: "needs_you.min_importance",
        label: "Needs you threshold",
        help: "The least important mail that shows in Needs you.",
        kind: Kind::Choice(IMPORTANCES),
        per_project: true,
        enforced: true,
        default: || json!("high"),
    },
    KeySpec {
        key: "needs_you.escalate_after_hours",
        label: "Agent problems show after",
        help: "Hours an agent-side problem (CI failing, a PR closed or merged elsewhere, a PR \
               conflict or overlap, a review) lasts before Needs you shows it; its agent is \
               told at once. Decisions always show at once. 0 shows problems at once.",
        kind: Kind::Int { min: 0, max: 168 },
        per_project: true,
        enforced: true,
        default: || json!(6),
    },
    KeySpec {
        key: "needs_you.conflict_after_hours",
        label: "PR conflicts and overlaps after",
        help: "Hours a pull request may conflict with its base, or two open pull requests may \
               change the same files, before Needs you shows it; 0 never shows them. When not \
               set, they follow \"Agent problems show after\".",
        kind: Kind::Int { min: 0, max: 168 },
        per_project: true,
        enforced: true,
        default: || json!(6),
    },
    // Session handoff (docs/superpowers/specs/2026-12-01-session-handoff-design.md).
    // All five act: the triggers (context, task done) and the pane driver.
    KeySpec {
        key: "handoff.enabled",
        label: "Session handoff",
        help: "Axle asks a session to write a handoff and continues in a fresh one when its \
               context fills or it finishes a task. The Hand off button works either way.",
        kind: Kind::Bool,
        per_project: true,
        enforced: true,
        default: || json!(false),
    },
    KeySpec {
        key: "handoff.context_percent",
        label: "Hand off at",
        help: "How full a session's context is, in percent, before Axle asks for a handoff. \
               Below the harness's own auto-compaction.",
        kind: Kind::Int { min: 40, max: 90 },
        per_project: true,
        enforced: true,
        default: || json!(70),
    },
    KeySpec {
        key: "handoff.on_context",
        label: "Hand off when context fills",
        help: "Ask for a handoff when the context reaches the threshold above.",
        kind: Kind::Bool,
        per_project: true,
        enforced: true,
        default: || json!(true),
    },
    KeySpec {
        key: "handoff.on_task_done",
        label: "Hand off after each finished task (needs herdr or tmux)",
        help: "Ask for a handoff when a session finishes a task and holds no other; only \
               where herdr or tmux can clear the session in place.",
        kind: Kind::Bool,
        per_project: true,
        enforced: true,
        default: || json!(false),
    },
    KeySpec {
        key: "handoff.driver",
        label: "Reset with",
        help: "What clears a session in place after its handoff is saved. Without one, Axle \
               asks you to type /clear.",
        kind: Kind::Choice(HANDOFF_DRIVERS),
        per_project: true,
        enforced: true,
        default: || json!("herdr"),
    },
];

/// The registered key `key`.
pub fn spec(key: &str) -> Option<&'static KeySpec> {
    KEYS.iter().find(|s| s.key == key)
}

/// The deprecated `AXL_DONE_AUTO_ACK_DAYS`, set once at server start.
static AUTO_ACK_FALLBACK: OnceLock<u32> = OnceLock::new();

/// Makes `days` (the deprecated `AXL_DONE_AUTO_ACK_DAYS`, already clamped to 1–90) the
/// built-in default of `done.auto_ack_days`. Only the first call counts; `axl serve` makes
/// it once, before serving.
pub fn set_auto_ack_fallback(days: u32) {
    let _ = AUTO_ACK_FALLBACK.set(days.clamp(1, 90));
}

fn auto_ack_fallback() -> Option<u32> {
    AUTO_ACK_FALLBACK.get().copied()
}

/// One quiet range, in minutes after midnight; `end` before `start` wraps past midnight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuietRange {
    pub start: u16,
    pub end: u16,
}

impl QuietRange {
    /// Whether `minute` (after midnight) falls in the range: from `start` (inclusive) to
    /// `end` (exclusive).
    pub fn contains(&self, minute: u16) -> bool {
        if self.start < self.end {
            (self.start..self.end).contains(&minute)
        } else {
            minute >= self.start || minute < self.end
        }
    }
}

/// `work.quiet_hours`, read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QuietHours {
    pub ranges: Vec<QuietRange>,
    /// The human's own posts, replies and decisions still wake agents.
    pub human_mail_only: bool,
}

impl QuietHours {
    /// Whether `local` (a time of day) is inside any range.
    pub fn quiet_at(&self, local: time::Time) -> bool {
        let minute = u16::from(local.hour()) * 60 + u16::from(local.minute());
        self.ranges.iter().any(|r| r.contains(minute))
    }
}

/// Why a setting write was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SettingError {
    #[error("unknown setting {0:?}")]
    UnknownKey(String),
    #[error("{key} {why}")]
    Invalid { key: &'static str, why: String },
    #[error("{0} is set in your defaults only, not per project")]
    UserOnly(&'static str),
}

/// Checks `value` for `key` in `scope`; returns the registered key and the canonical value.
pub fn check(
    scope: SettingScope,
    key: &str,
    value: &Value,
) -> Result<(&'static KeySpec, Value), SettingError> {
    let spec = check_key(scope, key)?;
    let value = spec
        .validate(value)
        .map_err(|why| SettingError::Invalid { key: spec.key, why })?;
    Ok((spec, value))
}

/// Checks that `key` is registered and may be set in `scope`.
pub fn check_key(scope: SettingScope, key: &str) -> Result<&'static KeySpec, SettingError> {
    let spec = spec(key).ok_or_else(|| SettingError::UnknownKey(key.to_string()))?;
    if matches!(scope, SettingScope::Project(_)) && !spec.per_project {
        return Err(SettingError::UserOnly(spec.key));
    }
    Ok(spec)
}

fn choice(v: &Value, options: &[&str]) -> Result<Value, String> {
    match v.as_str() {
        Some(s) if options.contains(&s) => Ok(json!(s)),
        _ => Err(format!("must be one of {}", options.join(", "))),
    }
}

/// The object `v` with exactly the fields `fields`, else why not.
fn object<'a>(v: &'a Value, fields: &[&str]) -> Result<&'a Map<String, Value>, String> {
    let o = v
        .as_object()
        .ok_or_else(|| format!("must be an object with {}", fields.join(", ")))?;
    if let Some(extra) = o.keys().find(|k| !fields.contains(&k.as_str())) {
        return Err(format!("has an unknown field {extra:?}"));
    }
    if let Some(missing) = fields.iter().find(|f| !o.contains_key(**f)) {
        return Err(format!("is missing the field {missing:?}"));
    }
    Ok(o)
}

fn field(o: &Map<String, Value>, name: &str, options: &[&str]) -> Result<Value, String> {
    choice(&o[name], options).map_err(|why| format!("{name} {why}"))
}

fn default_view(v: &Value) -> Result<Value, String> {
    let o = object(v, &["page", "layout", "project"])?;
    let page = field(o, "page", PAGES)?;
    let layout = field(o, "layout", LAYOUTS)?;
    let project = match o["project"].as_str().map(str::trim) {
        Some(p)
            if !p.is_empty()
                && p.chars().count() <= MAX_PROJECT_KEY
                && !p.chars().any(char::is_control) =>
        {
            p.to_string()
        }
        _ => return Err("project must be \"all\" or a project key".to_string()),
    };
    Ok(json!({"page": page, "layout": layout, "project": project}))
}

/// A GitHub login in its canonical form: trimmed, without a leading `@` or a trailing
/// `[bot]`, lowercase. `None` when it cannot be a login.
pub fn normalize_login(s: &str) -> Option<String> {
    let s = s.trim();
    let s = s.strip_prefix('@').unwrap_or(s);
    let lower = s.to_ascii_lowercase();
    let lower = lower.strip_suffix("[bot]").unwrap_or(&lower).to_string();
    (!lower.is_empty()
        && lower.len() <= 100
        && lower
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    .then_some(lower)
}

fn logins(v: &Value) -> Result<Value, String> {
    let items = v
        .as_array()
        .ok_or_else(|| "must be a list of GitHub logins".to_string())?;
    let mut out: Vec<String> = Vec::new();
    for item in items {
        let raw = item
            .as_str()
            .ok_or_else(|| "must be a list of GitHub logins".to_string())?;
        let login = normalize_login(raw).ok_or_else(|| format!("{raw:?} is not a GitHub login"))?;
        if !out.contains(&login) {
            out.push(login);
        }
    }
    if out.len() > MAX_LOGINS {
        return Err(format!("may hold at most {MAX_LOGINS} logins"));
    }
    Ok(json!(out))
}

fn usage_display(v: &Value) -> Result<Value, String> {
    let o = object(v, &["show", "currency"])?;
    let show = field(o, "show", USAGE_SHOW)?;
    let currency = field(o, "currency", CURRENCIES)?;
    Ok(json!({"show": show, "currency": currency}))
}

/// `HH:MM` (24-hour) as minutes after midnight.
pub fn parse_clock(s: &str) -> Option<u16> {
    let (h, m) = s.split_once(':')?;
    if h.len() != 2 || m.len() != 2 {
        return None;
    }
    let (h, m): (u16, u16) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

fn quiet_hours(v: &Value) -> Result<Value, String> {
    let o = object(v, &["ranges", "human_mail_only"])?;
    let human_mail_only = o["human_mail_only"]
        .as_bool()
        .ok_or_else(|| "human_mail_only must be true or false".to_string())?;
    let ranges = o["ranges"]
        .as_array()
        .ok_or_else(|| "ranges must be a list".to_string())?;
    if ranges.len() > MAX_QUIET_RANGES {
        return Err(format!("ranges may hold at most {MAX_QUIET_RANGES} ranges"));
    }
    let mut out = Vec::with_capacity(ranges.len());
    for r in ranges {
        let r = object(r, &["start", "end"]).map_err(|why| format!("range {why}"))?;
        let at = |name: &str| {
            r[name]
                .as_str()
                .filter(|s| parse_clock(s).is_some())
                .ok_or_else(|| format!("range {name} must be a time like 22:00"))
        };
        let (start, end) = (at("start")?, at("end")?);
        if start == end {
            return Err(format!("range {start}-{end} is empty"));
        }
        out.push(json!({"start": start, "end": end}));
    }
    Ok(json!({"ranges": out, "human_mail_only": human_mail_only}))
}

// ---------------------------------------------------------------- resolution

/// One key's effective value and where it came from.
#[derive(Debug, Clone)]
pub struct EffectiveSetting {
    pub spec: &'static KeySpec,
    pub value: Value,
    pub source: Source,
    /// The owner's own value, when set (what a project tab inherits).
    pub user: Option<Value>,
    /// The project's own value, when set.
    pub project: Option<Value>,
}

/// Every registered key resolved for the owner, or for one project.
#[derive(Debug, Clone)]
pub struct Effective {
    pub entries: Vec<EffectiveSetting>,
}

/// The card layout `ui.default_view` asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultView {
    pub page: String,
    pub compact: bool,
    /// The project key, or `None` for all projects.
    pub project: Option<String>,
}

/// The `handoff.*` keys, read (session handoff design, "Settings").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandoffSettings {
    /// Gates the automatic triggers (the Hand off button works regardless).
    pub enabled: bool,
    pub context_percent: u32,
    pub on_context: bool,
    pub on_task_done: bool,
    /// The driver the project allows: `Herdr` allows herdr, `Tmux` allows herdr and tmux,
    /// `None` (`handoff.driver = none`) always asks the human.
    pub driver: Option<PaneDriver>,
}

/// What the usage line shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsageDisplay {
    pub tokens: bool,
    pub cost: bool,
}

/// The autonomy keys of one project (`Effective::autonomy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutonomySettings {
    /// `off`, `resume`, `pickup` or `chain`.
    pub mode: &'static str,
    pub idle_minutes: u32,
    pub max_nudges: u32,
    pub limit_percent: u32,
    /// Whole US dollars a day for API-key sessions.
    pub daily_budget_usd: u32,
}

impl Effective {
    /// Resolves the owner's rows and, for a project, its rows. Rows with unknown keys or
    /// values the registry no longer accepts are ignored, and so is a project row for a key
    /// that is set in the owner's defaults only.
    pub fn resolve(user: &[StoredSetting], project: Option<&[StoredSetting]>) -> Self {
        let valid = |rows: &[StoredSetting], spec: &KeySpec| {
            rows.iter()
                .find(|r| r.key == spec.key)
                .and_then(|r| spec.validate(&r.value).ok())
        };
        let entries = KEYS
            .iter()
            .map(|spec| {
                let user = valid(user, spec);
                let project = project
                    .filter(|_| spec.per_project)
                    .and_then(|rows| valid(rows, spec));
                let (value, source) = match (&project, &user) {
                    (Some(v), _) => (v.clone(), Source::Project),
                    (None, Some(v)) => (v.clone(), Source::User),
                    (None, None) => (spec.default_value(), Source::Default),
                };
                EffectiveSetting {
                    spec,
                    value,
                    source,
                    user,
                    project,
                }
            })
            .collect();
        Self { entries }
    }

    /// Every key at its built-in default.
    pub fn defaults() -> Self {
        Self::resolve(&[], None)
    }

    pub fn get(&self, key: &str) -> Option<&EffectiveSetting> {
        self.entries.iter().find(|e| e.spec.key == key)
    }

    fn value(&self, key: &str) -> Value {
        self.get(key)
            .map(|e| e.value.clone())
            .or_else(|| spec(key).map(KeySpec::default_value))
            .unwrap_or(Value::Null)
    }

    /// `ui.board_column_cap`.
    pub fn board_column_cap(&self) -> usize {
        self.value("ui.board_column_cap").as_u64().unwrap_or(12) as usize
    }

    /// `ui.board_delivery_layout` is `stages`: one board column per delivery stage instead of
    /// the single Shipping column.
    pub fn board_stage_columns(&self) -> bool {
        self.value("ui.board_delivery_layout").as_str() == Some("stages")
    }

    /// `ui.theme`: `light`, `dark` or `system`.
    pub fn theme(&self) -> &'static str {
        let v = self.value("ui.theme");
        THEMES
            .iter()
            .copied()
            .find(|t| v.as_str() == Some(*t))
            .unwrap_or("system")
    }

    /// `ui.default_view`.
    pub fn default_view(&self) -> DefaultView {
        let v = self.value("ui.default_view");
        let text = |name: &str, fallback: &str| {
            v.get(name)
                .and_then(Value::as_str)
                .unwrap_or(fallback)
                .to_string()
        };
        let project = text("project", "all");
        DefaultView {
            page: text("page", "board"),
            compact: text("layout", "full") == "compact",
            project: (project != "all").then_some(project),
        }
    }

    /// `ui.usage_display`.
    pub fn usage_display(&self) -> UsageDisplay {
        let v = self.value("ui.usage_display");
        let show = v.get("show").and_then(Value::as_str).unwrap_or("both");
        UsageDisplay {
            tokens: show != "cost",
            cost: show != "tokens",
        }
    }

    /// `work.auto_start_peer_requests`.
    pub fn auto_start_peer_requests(&self) -> bool {
        self.value("work.auto_start_peer_requests")
            .as_bool()
            .unwrap_or(false)
    }

    /// `work.wake_on_new_task`.
    pub fn wake_on_new_task(&self) -> bool {
        self.value("work.wake_on_new_task")
            .as_bool()
            .unwrap_or(true)
    }

    /// `work.require_plan_default`.
    pub fn require_plan_default(&self) -> bool {
        self.value("work.require_plan_default")
            .as_bool()
            .unwrap_or(false)
    }

    /// `work.quiet_hours`.
    pub fn quiet_hours(&self) -> QuietHours {
        let v = self.value("work.quiet_hours");
        let ranges = v
            .get("ranges")
            .and_then(Value::as_array)
            .map(|rs| {
                rs.iter()
                    .filter_map(|r| {
                        let at =
                            |name: &str| r.get(name).and_then(Value::as_str).and_then(parse_clock);
                        Some(QuietRange {
                            start: at("start")?,
                            end: at("end")?,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        QuietHours {
            ranges,
            human_mail_only: v
                .get("human_mail_only")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }
    }

    /// `done.auto_ack_days`: `None` when it is 0 (never auto-ack).
    pub fn auto_ack_days(&self) -> Option<u32> {
        let days = self
            .value("done.auto_ack_days")
            .as_u64()
            .map_or(DEFAULT_AUTO_ACK_DAYS, |n| n as u32);
        (days > 0).then_some(days)
    }

    /// `delivery.allow_ui_merge`.
    pub fn allow_ui_merge(&self) -> bool {
        self.value("delivery.allow_ui_merge")
            .as_bool()
            .unwrap_or(false)
    }

    /// `delivery.auto_complete`.
    pub fn auto_complete(&self) -> bool {
        self.value("delivery.auto_complete")
            .as_bool()
            .unwrap_or(true)
    }

    /// `delivery.auto_merge`: `off`, `docs_test_ci`, `small` or `all`.
    pub fn auto_merge(&self) -> &'static str {
        self.one_of("delivery.auto_merge", AUTO_MERGE_SCOPES)
    }

    /// `delivery.auto_merge_migrations`.
    pub fn auto_merge_migrations(&self) -> bool {
        self.value("delivery.auto_merge_migrations")
            .as_bool()
            .unwrap_or(false)
    }

    /// `delivery.merge_method`: `auto`, `merge`, `squash` or `rebase`.
    pub fn merge_method(&self) -> &'static str {
        self.one_of("delivery.merge_method", MERGE_METHODS)
    }

    /// `delivery.auto_merge_max_lines`.
    pub fn auto_merge_max_lines(&self) -> i64 {
        self.value("delivery.auto_merge_max_lines")
            .as_i64()
            .unwrap_or(200)
    }

    /// `delivery.update_branch`: `auto`, `rebase`, `merge` or `off`.
    pub fn update_branch(&self) -> &'static str {
        self.one_of("delivery.update_branch", UPDATE_BRANCH)
    }

    /// `delivery.native_auto_merge`: `off` or `auto`.
    pub fn native_auto_merge(&self) -> &'static str {
        self.one_of("delivery.native_auto_merge", NATIVE_AUTO_MERGE)
    }

    /// `review.check_apps`, normalised.
    pub fn review_check_apps(&self) -> Vec<String> {
        self.login_list("review.check_apps")
    }

    /// `delivery.agent_identity`, normalised.
    pub fn agent_identity(&self) -> Vec<String> {
        self.login_list("delivery.agent_identity")
    }

    /// `review.source`: `either`, `github` or `local`.
    pub fn review_source(&self) -> &'static str {
        self.one_of("review.source", REVIEW_SOURCES)
    }

    /// `review.min_rounds`.
    pub fn review_min_rounds(&self) -> i64 {
        self.value("review.min_rounds").as_i64().unwrap_or(1)
    }

    /// `review.reviewers`, normalised (empty: any qualifying reviewer).
    pub fn review_reviewers(&self) -> Vec<String> {
        self.login_list("review.reviewers")
    }

    /// `review.github_wait_minutes`.
    pub fn review_github_wait_minutes(&self) -> i64 {
        self.value("review.github_wait_minutes")
            .as_i64()
            .unwrap_or(30)
    }

    /// The value of the choice key `key`, the first option when unreadable.
    fn one_of(&self, key: &str, options: &'static [&'static str]) -> &'static str {
        let v = self.value(key);
        options
            .iter()
            .copied()
            .find(|o| v.as_str() == Some(*o))
            .unwrap_or(options[0])
    }

    fn login_list(&self, key: &str) -> Vec<String> {
        self.value(key)
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .filter_map(normalize_login)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `delivery.retarget_stacked`.
    pub fn retarget_stacked(&self) -> bool {
        self.value("delivery.retarget_stacked")
            .as_bool()
            .unwrap_or(true)
    }

    /// `work.stall_minutes`.
    pub fn stall_minutes(&self) -> i64 {
        self.value("work.stall_minutes").as_i64().unwrap_or(30)
    }

    /// The autonomy keys, read together.
    pub fn autonomy(&self) -> AutonomySettings {
        let int = |key: &str, fallback: u32| {
            self.value(key)
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(fallback)
        };
        let mode = self.value("work.autonomy");
        AutonomySettings {
            mode: AUTONOMY_MODES
                .iter()
                .copied()
                .find(|m| mode.as_str() == Some(*m))
                .unwrap_or("off"),
            idle_minutes: int("work.autonomy_idle_minutes", 15),
            max_nudges: int("work.autonomy_max_nudges", 3),
            limit_percent: int("work.autonomy_limit_percent", 80),
            daily_budget_usd: int("work.autonomy_daily_budget", 20),
        }
    }

    /// `work.autonomy_daily_budget_all` in whole US dollars: `None` when it is 0 (no
    /// owner-wide budget).
    pub fn autonomy_budget_all_usd(&self) -> Option<u32> {
        self.value("work.autonomy_daily_budget_all")
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0)
    }

    /// `work.max_parallel_builds`: autonomy's busy-session limit per machine.
    pub fn max_parallel_builds(&self) -> u32 {
        self.value("work.max_parallel_builds")
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(3)
    }

    /// `review.max_rounds`.
    pub fn review_max_rounds(&self) -> i64 {
        self.value("review.max_rounds").as_i64().unwrap_or(5)
    }

    /// `review.local`: agents review their diff locally before pushing.
    pub fn review_local(&self) -> bool {
        self.value("review.local").as_bool().unwrap_or(true)
    }

    /// `review.local_rounds`.
    pub fn review_local_rounds(&self) -> u32 {
        self.value("review.local_rounds")
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(2)
    }

    /// `review.local_reviewer`: `auto`, `codex` or `claude`.
    pub fn review_local_reviewer(&self) -> &'static str {
        let v = self.value("review.local_reviewer");
        LOCAL_REVIEWERS
            .iter()
            .copied()
            .find(|r| v.as_str() == Some(*r))
            .unwrap_or("auto")
    }

    /// `review.blocking_severity`: findings at it or more severe block a merge.
    pub fn blocking_severity(&self) -> Severity {
        self.value("review.blocking_severity")
            .as_str()
            .and_then(|s| s.parse().ok())
            .filter(|s| *s != Severity::P0)
            .unwrap_or(Severity::P2)
    }

    /// `needs_you.min_importance`.
    pub fn needs_you_min_importance(&self) -> Importance {
        match self.value("needs_you.min_importance").as_str() {
            Some("normal") => Importance::Normal,
            Some("urgent") => Importance::Urgent,
            _ => Importance::High,
        }
    }

    /// `needs_you.conflict_after_hours`: how long a PR conflicts before Needs you shows it;
    /// `None` when 0 (never).
    /// `needs_you.conflict_after_hours`, only when it is set for the project or the owner
    /// (`None`: unset, so conflicts follow `escalate_after_hours`). `Some(None)` is 0: never.
    pub fn conflict_after_hours(&self) -> Option<Option<i64>> {
        let e = self.get("needs_you.conflict_after_hours")?;
        if e.source == Source::Default {
            return None;
        }
        let hours = e.value.as_i64().unwrap_or(6);
        Some((hours > 0).then_some(hours))
    }

    /// `needs_you.escalate_after_hours`: hours an agent-side problem waits before Needs you
    /// shows it (0: at once).
    pub fn escalate_after_hours(&self) -> i64 {
        self.value("needs_you.escalate_after_hours")
            .as_i64()
            .unwrap_or(6)
            .max(0)
    }

    /// The `handoff.*` keys.
    pub fn handoff(&self) -> HandoffSettings {
        let flag = |key: &str, fallback: bool| self.value(key).as_bool().unwrap_or(fallback);
        HandoffSettings {
            enabled: flag("handoff.enabled", false),
            context_percent: self
                .value("handoff.context_percent")
                .as_u64()
                .map_or(70, |n| n as u32),
            on_context: flag("handoff.on_context", true),
            on_task_done: flag("handoff.on_task_done", false),
            driver: match self.value("handoff.driver").as_str() {
                Some("none") => None,
                Some("tmux") => Some(PaneDriver::Tmux),
                _ => Some(PaneDriver::Herdr),
            },
        }
    }

    /// `{key: {"value", "source", "enforced"}}`, what agents read (`settings_get`,
    /// `whoami`, `GET /v1/settings`).
    pub fn to_json(&self) -> Value {
        let mut out = Map::new();
        for e in &self.entries {
            out.insert(
                e.spec.key.to_string(),
                json!({
                    "value": e.value,
                    "source": e.source,
                    "enforced": e.spec.enforced,
                }),
            );
        }
        Value::Object(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(key: &str, value: Value) -> StoredSetting {
        StoredSetting {
            key: key.into(),
            value,
            updated_at: time::macros::datetime!(2026-11-28 9:00 UTC),
            updated_by: "human".into(),
        }
    }

    #[test]
    fn every_default_passes_its_own_validator() {
        for spec in &KEYS {
            assert_eq!(
                spec.validate(&spec.default_value()),
                Ok(spec.default_value()),
                "{}",
                spec.key
            );
        }
        let mut keys: Vec<_> = KEYS.iter().map(|s| s.key).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), KEYS.len(), "every key once");
    }

    #[test]
    fn unknown_keys_and_bad_values_are_refused() {
        let user = SettingScope::User;
        assert_eq!(
            check(user, "ui.nope", &json!(1)),
            Err(SettingError::UnknownKey("ui.nope".into()))
        );
        assert!(check(user, "ui.board_column_cap", &json!(3)).is_err());
        assert!(check(user, "ui.board_column_cap", &json!(51)).is_err());
        assert!(check(user, "ui.board_column_cap", &json!("12")).is_err());
        assert_eq!(
            check(user, "ui.board_column_cap", &json!(50)).unwrap().1,
            json!(50)
        );
        assert!(check(user, "ui.theme", &json!("blue")).is_err());
        assert!(check(user, "delivery.allow_ui_merge", &json!("yes")).is_err());
        assert!(check(user, "delivery.auto_complete", &json!("on")).is_err());
        assert!(check(user, "delivery.auto_complete", &json!(false)).is_ok());
        assert!(check(user, "done.auto_ack_days", &json!(0)).is_ok());
        assert!(check(user, "ui.usage_display", &json!({"show": "cost"})).is_err());
        assert!(
            check(
                user,
                "ui.usage_display",
                &json!({"show": "cost", "currency": "EUR"})
            )
            .is_err()
        );
        assert!(
            check(
                user,
                "ui.default_view",
                &json!({"page": "board", "layout": "full", "project": "all", "x": 1})
            )
            .is_err()
        );
        let project = SettingScope::Project(ProjectId::new());
        assert_eq!(
            check(project, "ui.theme", &json!("dark")),
            Err(SettingError::UserOnly("ui.theme"))
        );
        assert!(check(project, "ui.board_column_cap", &json!(20)).is_ok());
    }

    #[test]
    fn board_delivery_layout_is_single_or_stages_per_project() {
        let user = SettingScope::User;
        let key = "ui.board_delivery_layout";
        assert!(!Effective::defaults().board_stage_columns());
        assert_eq!(
            Effective::defaults().get(key).unwrap().value,
            json!("single")
        );
        for bad in [json!("columns"), json!(""), json!(true), json!(["stages"])] {
            assert!(check(user, key, &bad).is_err(), "{bad}");
        }
        assert_eq!(
            check(user, key, &json!("stages")).unwrap().1,
            json!("stages")
        );
        let project = SettingScope::Project(ProjectId::new());
        assert!(check(project, key, &json!("single")).is_ok());
        let e = Effective::resolve(
            &[row(key, json!("stages"))],
            Some(&[row(key, json!("single"))]),
        );
        assert!(!e.board_stage_columns(), "the project wins");
        assert!(Effective::resolve(&[row(key, json!("stages"))], None).board_stage_columns());
    }

    #[test]
    fn quiet_hours_take_valid_ranges_only() {
        let ok = json!({"ranges": [{"start": "22:00", "end": "07:00"}], "human_mail_only": true});
        assert_eq!(
            check(SettingScope::User, "work.quiet_hours", &ok)
                .unwrap()
                .1,
            ok
        );
        for bad in [
            json!({"ranges": [{"start": "22:00", "end": "22:00"}], "human_mail_only": false}),
            json!({"ranges": [{"start": "24:00", "end": "07:00"}], "human_mail_only": false}),
            json!({"ranges": [{"start": "9:00", "end": "17:00"}], "human_mail_only": false}),
            json!({"ranges": [], "human_mail_only": "no"}),
            json!({"ranges": vec![json!({"start": "01:00", "end": "02:00"}); 9], "human_mail_only": false}),
        ] {
            assert!(
                check(SettingScope::User, "work.quiet_hours", &bad).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_project_override_wins_then_the_user_then_the_default() {
        let user = [
            row("ui.board_column_cap", json!(20)),
            row("ui.theme", json!("dark")),
            row("review.max_rounds", json!(99)),
            row("bogus", json!(1)),
        ];
        let project = [
            row("ui.board_column_cap", json!(8)),
            row("ui.theme", json!("light")),
        ];
        let e = Effective::resolve(&user, Some(&project));
        let cap = e.get("ui.board_column_cap").unwrap();
        assert_eq!((cap.source, cap.value.clone()), (Source::Project, json!(8)));
        assert_eq!(cap.user, Some(json!(20)));
        assert_eq!(e.board_column_cap(), 8);
        // The theme is set in the owner's defaults only; the project row is ignored.
        assert_eq!(e.theme(), "dark");
        assert_eq!(e.get("ui.theme").unwrap().source, Source::User);
        // An out-of-range stored value falls back to the default.
        let rounds = e.get("review.max_rounds").unwrap();
        assert_eq!(
            (rounds.source, rounds.value.clone()),
            (Source::Default, json!(5))
        );
        assert_eq!(Effective::resolve(&user, None).board_column_cap(), 20);
        assert_eq!(Effective::defaults().board_column_cap(), 12);
        assert_eq!(e.to_json()["ui.board_column_cap"]["source"], "project");
        assert_eq!(e.to_json().as_object().unwrap().len(), KEYS.len());
    }

    #[test]
    fn typed_views_of_the_ui_keys() {
        let user = [
            row(
                "ui.default_view",
                json!({"page": "inbox", "layout": "compact", "project": "github.com/a/b"}),
            ),
            row(
                "ui.usage_display",
                json!({"show": "tokens", "currency": "USD"}),
            ),
        ];
        let e = Effective::resolve(&user, None);
        assert_eq!(
            e.default_view(),
            DefaultView {
                page: "inbox".into(),
                compact: true,
                project: Some("github.com/a/b".into()),
            }
        );
        assert_eq!(
            e.usage_display(),
            UsageDisplay {
                tokens: true,
                cost: false
            }
        );
        let d = Effective::defaults();
        assert_eq!(d.default_view().project, None);
        assert!(!d.default_view().compact);
        assert_eq!(d.theme(), "system");
    }

    #[test]
    fn typed_views_of_the_work_done_and_needs_you_keys() {
        let d = Effective::defaults();
        assert!(!d.auto_start_peer_requests());
        assert!(!d.require_plan_default());
        assert!(d.wake_on_new_task());
        assert_eq!(d.quiet_hours(), QuietHours::default());
        assert_eq!(d.auto_ack_days(), Some(DEFAULT_AUTO_ACK_DAYS));
        assert_eq!(d.needs_you_min_importance(), Importance::High);
        assert_eq!(d.conflict_after_hours(), None);
        assert_eq!(d.escalate_after_hours(), 6);
        assert_eq!(d.get("work.stall_minutes").unwrap().value, json!(30));
        assert!(d.get("work.stall_minutes").unwrap().spec.enforced);
        let user = [
            row("work.auto_start_peer_requests", json!(true)),
            row("work.require_plan_default", json!(true)),
            row("work.wake_on_new_task", json!(false)),
            row("done.auto_ack_days", json!(0)),
            row("needs_you.min_importance", json!("normal")),
            row("needs_you.conflict_after_hours", json!(0)),
            row(
                "work.quiet_hours",
                json!({"ranges": [{"start": "22:30", "end": "07:00"}], "human_mail_only": true}),
            ),
        ];
        let e = Effective::resolve(&user, None);
        assert!(e.auto_start_peer_requests());
        assert!(e.require_plan_default());
        assert!(!e.wake_on_new_task());
        assert_eq!(e.auto_ack_days(), None);
        assert_eq!(e.needs_you_min_importance(), Importance::Normal);
        assert_eq!(e.conflict_after_hours(), Some(None));
        let q = e.quiet_hours();
        assert!(q.human_mail_only);
        assert_eq!(
            q.ranges,
            vec![QuietRange {
                start: 22 * 60 + 30,
                end: 7 * 60
            }]
        );
    }

    #[test]
    fn quiet_ranges_include_the_start_exclude_the_end_and_may_wrap() {
        let at = |h: u8, m: u8| time::Time::from_hms(h, m, 0).unwrap();
        let night = QuietHours {
            ranges: vec![QuietRange {
                start: 22 * 60,
                end: 7 * 60,
            }],
            human_mail_only: false,
        };
        assert!(night.quiet_at(at(22, 0)));
        assert!(night.quiet_at(at(23, 59)));
        assert!(night.quiet_at(at(0, 0)));
        assert!(night.quiet_at(at(6, 59)));
        assert!(!night.quiet_at(at(7, 0)));
        assert!(!night.quiet_at(at(21, 59)));
        let lunch = QuietHours {
            ranges: vec![QuietRange {
                start: 12 * 60,
                end: 13 * 60,
            }],
            human_mail_only: false,
        };
        assert!(lunch.quiet_at(at(12, 30)));
        assert!(!lunch.quiet_at(at(13, 0)));
        assert!(!lunch.quiet_at(at(11, 59)));
        assert!(!QuietHours::default().quiet_at(at(3, 0)));
    }

    #[test]
    fn scopes_round_trip_through_the_column() {
        let p = ProjectId::new();
        for s in [SettingScope::User, SettingScope::Project(p)] {
            assert_eq!(SettingScope::from_db(&s.db_key()), Ok(s));
        }
        assert!(SettingScope::from_db("project:x").is_err());
    }

    // ------------------------------------------------------------ autonomy keys

    #[test]
    fn escalate_after_hours_validates_and_conflicts_follow_it_when_unset() {
        let key = "needs_you.escalate_after_hours";
        let s = spec(key).unwrap();
        assert!(s.per_project && s.enforced);
        assert_eq!(s.default_value(), json!(6));
        let p = SettingScope::Project(ProjectId::new());
        for ok in [0, 6, 168] {
            assert_eq!(check(p, key, &json!(ok)).unwrap().1, json!(ok));
        }
        for bad in [json!(-1), json!(169)] {
            assert!(check(p, key, &bad).is_err(), "{bad}");
        }
        let defaults = Effective::defaults();
        assert_eq!(defaults.escalate_after_hours(), 6);
        assert_eq!(defaults.conflict_after_hours(), None, "unset");
        let user = Effective::resolve(&[row("needs_you.conflict_after_hours", json!(0))], None);
        assert_eq!(user.conflict_after_hours(), Some(None), "0 is never");
        let project = Effective::resolve(
            &[],
            Some(&[row("needs_you.conflict_after_hours", json!(3))]),
        );
        assert_eq!(project.conflict_after_hours(), Some(Some(3)));
    }

    #[test]
    fn conflict_after_hours_validates_per_project() {
        let key = "needs_you.conflict_after_hours";
        let s = spec(key).unwrap();
        assert!(s.per_project && s.enforced);
        let p = SettingScope::Project(ProjectId::new());
        for ok in [0, 6, 168] {
            assert_eq!(check(p, key, &json!(ok)).unwrap().1, json!(ok));
        }
        for bad in [json!(-1), json!(169), json!("6")] {
            assert!(check(p, key, &bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn autonomy_keys_validate() {
        let user = SettingScope::User;
        let range = |key: &str, min: i64, max: i64| {
            for ok in [min, max] {
                assert_eq!(check(user, key, &json!(ok)).unwrap().1, json!(ok), "{key}");
            }
            for bad in [min - 1, max + 1] {
                assert_eq!(
                    check(user, key, &json!(bad)),
                    Err(SettingError::Invalid {
                        key: spec(key).unwrap().key,
                        why: format!("must be a whole number from {min} to {max}"),
                    }),
                    "{key} {bad}"
                );
            }
        };
        range("work.autonomy_idle_minutes", 5, 240);
        range("work.autonomy_max_nudges", 1, 10);
        range("work.autonomy_limit_percent", 50, 100);
        range("work.autonomy_daily_budget", 1, 10000);
        range("work.autonomy_daily_budget_all", 0, 100000);
        for mode in AUTONOMY_MODES {
            assert!(check(user, "work.autonomy", &json!(mode)).is_ok(), "{mode}");
        }
        assert_eq!(
            check(user, "work.autonomy", &json!("on")),
            Err(SettingError::Invalid {
                key: "work.autonomy",
                why: "must be one of off, resume, pickup, chain".into(),
            })
        );
        // All of them are acted on.
        for key in [
            "work.autonomy",
            "work.autonomy_idle_minutes",
            "work.autonomy_max_nudges",
            "work.autonomy_limit_percent",
            "work.autonomy_daily_budget",
            "work.autonomy_daily_budget_all",
        ] {
            assert!(spec(key).unwrap().enforced, "{key}");
        }
    }

    #[test]
    fn autonomy_budget_all_is_owner_only() {
        let project = SettingScope::Project(ProjectId::new());
        assert_eq!(
            check(project, "work.autonomy_daily_budget_all", &json!(50)),
            Err(SettingError::UserOnly("work.autonomy_daily_budget_all"))
        );
        for key in [
            "work.autonomy",
            "work.autonomy_idle_minutes",
            "work.autonomy_max_nudges",
            "work.autonomy_limit_percent",
            "work.autonomy_daily_budget",
        ] {
            assert!(spec(key).unwrap().per_project, "{key}");
        }
        assert!(
            check(
                SettingScope::User,
                "work.autonomy_daily_budget_all",
                &json!(50)
            )
            .is_ok()
        );
    }

    #[test]
    fn autonomy_defaults() {
        let d = Effective::defaults();
        assert_eq!(
            d.autonomy(),
            AutonomySettings {
                mode: "off",
                idle_minutes: 15,
                max_nudges: 3,
                limit_percent: 80,
                daily_budget_usd: 20,
            }
        );
        assert_eq!(d.autonomy_budget_all_usd(), None);
        let user = [
            row("work.autonomy", json!("chain")),
            row("work.autonomy_idle_minutes", json!(30)),
            row("work.autonomy_max_nudges", json!(5)),
            row("work.autonomy_limit_percent", json!(90)),
            row("work.autonomy_daily_budget", json!(7)),
            row("work.autonomy_daily_budget_all", json!(40)),
        ];
        let project = [row("work.autonomy", json!("resume"))];
        let e = Effective::resolve(&user, Some(&project));
        assert_eq!(
            e.autonomy(),
            AutonomySettings {
                mode: "resume",
                idle_minutes: 30,
                max_nudges: 5,
                limit_percent: 90,
                daily_budget_usd: 7,
            }
        );
        assert_eq!(e.autonomy_budget_all_usd(), Some(40));
    }
    #[test]
    fn handoff_keys_validate() {
        let user = SettingScope::User;
        assert!(check(user, "handoff.context_percent", &json!(39)).is_err());
        assert!(check(user, "handoff.context_percent", &json!(91)).is_err());
        assert!(check(user, "handoff.context_percent", &json!(40)).is_ok());
        assert!(check(user, "handoff.context_percent", &json!(90)).is_ok());
        assert_eq!(
            check(user, "handoff.driver", &json!("screen")),
            Err(SettingError::Invalid {
                key: "handoff.driver",
                why: "must be one of herdr, tmux, none".into()
            })
        );
        for key in [
            "handoff.enabled",
            "handoff.context_percent",
            "handoff.on_context",
            "handoff.on_task_done",
            "handoff.driver",
        ] {
            let spec = spec(key).unwrap();
            assert!(spec.per_project, "{key}");
            assert!(spec.enforced, "{key}");
        }
    }

    #[test]
    fn handoff_defaults() {
        assert_eq!(
            Effective::defaults().handoff(),
            HandoffSettings {
                enabled: false,
                context_percent: 70,
                on_context: true,
                on_task_done: false,
                driver: Some(PaneDriver::Herdr),
            }
        );
        let e = Effective::resolve(
            &[row("handoff.driver", json!("none"))],
            Some(&[
                row("handoff.enabled", json!(true)),
                row("handoff.context_percent", json!(55)),
            ]),
        );
        let h = e.handoff();
        assert!(h.enabled);
        assert_eq!(h.context_percent, 55);
        assert_eq!(h.driver, None);
        let tmux = Effective::resolve(&[row("handoff.driver", json!("tmux"))], None);
        assert_eq!(tmux.handoff().driver, Some(PaneDriver::Tmux));
    }

    #[test]
    fn auto_merge_keys_validate_and_default_off() {
        let e = Effective::defaults();
        assert_eq!(e.auto_merge(), "off");
        assert!(!e.auto_merge_migrations());
        assert_eq!(e.merge_method(), "auto");
        assert_eq!(e.review_source(), "either");
        assert_eq!(e.review_min_rounds(), 1);
        assert_eq!(e.review_github_wait_minutes(), 30);
        assert!(e.review_reviewers().is_empty() && e.agent_identity().is_empty());
        let p = SettingScope::Project(ProjectId::new());
        assert!(check(p, "delivery.auto_merge", &json!("docs_test_ci")).is_ok());
        assert!(check(p, "delivery.auto_merge", &json!("everything")).is_err());
        assert!(check(p, "delivery.merge_method", &json!("squash")).is_ok());
        assert!(check(p, "review.min_rounds", &json!(0)).is_err());
        assert!(check(p, "review.source", &json!("local")).is_ok());
    }

    #[test]
    fn auto_merge_scope_keys_validate_and_default() {
        let e = Effective::defaults();
        assert_eq!(e.auto_merge_max_lines(), 200);
        assert_eq!(e.update_branch(), "auto");
        assert_eq!(e.native_auto_merge(), "off");
        assert!(e.review_check_apps().is_empty());
        let p = SettingScope::Project(ProjectId::new());
        assert!(check(p, "delivery.auto_merge_max_lines", &json!(0)).is_err());
        assert!(check(p, "delivery.auto_merge_max_lines", &json!(50)).is_ok());
        for v in ["auto", "rebase", "merge", "off"] {
            assert!(check(p, "delivery.update_branch", &json!(v)).is_ok(), "{v}");
        }
        assert!(check(p, "delivery.update_branch", &json!("squash")).is_err());
        assert!(check(p, "delivery.native_auto_merge", &json!("auto")).is_ok());
        assert!(check(p, "delivery.native_auto_merge", &json!("on")).is_err());
        let (_, v) = check(p, "review.check_apps", &json!(["Review-Bot[bot]"])).unwrap();
        assert_eq!(v, json!(["review-bot"]));
    }

    #[test]
    fn logins_are_normalised_deduplicated_and_capped() {
        let p = SettingScope::Project(ProjectId::new());
        let (_, v) = check(
            p,
            "review.reviewers",
            &json!([" @Mario ", "chatgpt-codex-connector[bot]", "mario"]),
        )
        .unwrap();
        assert_eq!(v, json!(["mario", "chatgpt-codex-connector"]));
        assert!(check(p, "review.reviewers", &json!(["no spaces allowed"])).is_err());
        assert!(check(p, "review.reviewers", &json!("mario")).is_err());
        let many: Vec<String> = (0..33).map(|i| format!("u{i}")).collect();
        assert!(check(p, "delivery.agent_identity", &json!(many)).is_err());
        let e = Effective::resolve(&[], Some(&[row("delivery.agent_identity", json!(["Bot"]))]));
        assert_eq!(e.agent_identity(), ["bot"]);
    }
}
