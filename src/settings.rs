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

use crate::domain::{
    DeliveryStage, DeploySource, Importance, PaneDriver, ProjectDelivery, ProjectId, ReleaseSource,
    Severity,
};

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

/// Which layer an effective value came from, lowest first. The file layers' commit is on
/// [`EffectiveSetting::commit`] (shown as `workspace_repo@abc1234`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Default,
    /// The workspace repo's `axle.toml`.
    WorkspaceRepo,
    User,
    /// The project repo's `.axle/config.toml`.
    RepoFile,
    Project,
}

impl Source {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::WorkspaceRepo => "workspace_repo",
            Self::User => "user",
            Self::RepoFile => "repo_file",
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
    /// A finite number in `min..=max`.
    Float {
        min: f64,
        max: f64,
    },
    /// One of these strings.
    Choice(&'static [&'static str]),
    /// `{"page", "layout", "project"}`.
    DefaultView,
    /// `{"show", "currency"}`.
    UsageDisplay,
    /// `{"ranges": [{"start", "end"}], "human_mail_only"}`.
    QuietHours,
    /// `{"<rule id>": "poller" | "shadow" | "engine"}`: who acts for each delivery rule.
    EngineRules,
    /// Free text, trimmed: not empty, at most `max` characters, no control characters but
    /// line breaks and tabs.
    Text {
        max: usize,
    },
    /// A GitHub account login (`octo`, `chatgpt-codex-connector[bot]`).
    Login,
    /// `{"high": [globs], "low": [globs], "default": "high" | "low"}`: which changed paths
    /// make a pull request high or low risk for auto-merge, plus an optional `"presets":
    /// [names]` merged in when read (`delivery::engine::tier_presets`).
    RiskTiers,
    /// `{"<name>": {"description", "high", "low", "default"}}`: the owner's own auto-merge
    /// presets.
    RiskPresets,
    /// `{"<name>": {"title", "body", "when", "if_open", "start_now", "priority"}}`: recurring
    /// tasks (`crate::schedule`).
    Schedules,
    /// `{"<name>": {"on", "title", "body", "key", "where", "contains", "pick", "priority",
    /// "job"}}`: event triggers (`crate::trigger`).
    Triggers,
    /// `{"mode": "shadow" | "live", "names": {label: name}}` for Axle PR labels.
    LabelPolicy,
    /// `{"<harness>": "<model>" | "best"}`: the model each harness plans on.
    PlanningModels,
    /// Agent instructions (`service::context`): free text like `Text`, capped at
    /// `context::MAX_LAYER` UTF-8 bytes, since that is what the hook budget counts.
    Instructions,
    /// A fleet node's name, or blank for any node: one word, at most 100 characters.
    NodeName,
    /// A list of fleet node labels (`["arm64", "executor:docker"]`), each one word.
    Labels,
    /// A list of path globs, normalised as task paths are, at most `MAX_TIER_GLOBS`.
    Globs,
    /// `[{"id", "text", "reset_on_push"?}]`: extra PR verification checklist items.
    ChecklistItems,
    /// A subset of the delivery stages, stored in stage order without repeats.
    Stages,
    /// A tag prefix glob (`crate::shared::signal::check_tag_pattern`), or blank for every tag.
    TagPattern,
    /// A deploy environment name (`crate::shared::signal::check_environment`).
    Environment,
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
    /// Whether a config file's change to it waits for the owner's approval (a pending
    /// change) instead of applying.
    pub gated: bool,
    /// Whether a config file may set or lock it. `false`: a file naming it is refused whole.
    pub from_file: bool,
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
            Kind::Float { min, max } => match v.as_f64() {
                Some(n) if (min..=max).contains(&n) => Ok(json!(n)),
                _ => Err(format!("must be a number from {min:.1} to {max:.1}")),
            },
            Kind::Choice(options) => choice(v, options),
            Kind::DefaultView => default_view(v),
            Kind::UsageDisplay => usage_display(v),
            Kind::QuietHours => quiet_hours(v),
            Kind::EngineRules => engine_rules(v),
            Kind::Text { max } => text(v, max),
            Kind::Login => login(v),
            Kind::RiskTiers => risk_tiers(v),
            Kind::RiskPresets => risk_presets(v),
            Kind::Schedules => schedules(v),
            Kind::Triggers => triggers(v),
            Kind::LabelPolicy => label_policy(v),
            Kind::PlanningModels => planning_models(v),
            Kind::Instructions => instructions(v),
            Kind::NodeName => node_name(v),
            Kind::Labels => labels(v),
            Kind::Globs => globs(v),
            Kind::ChecklistItems => checklist_items(v),
            Kind::Stages => stages(v),
            Kind::TagPattern => tag_pattern(v),
            Kind::Environment => environment(v),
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
/// `review.source`: where a PR's review proof may come from.
pub const REVIEW_SOURCES: &[&str] = &["github", "local", "either"];
/// `guardrails.enforce`: what `task_complete` does without a passing `axl check` result.
pub const GUARDRAIL_MODES: &[&str] = &["off", "warn", "block"];
/// `review.request_as`: who posts Axle's review request.
pub const REVIEW_REQUEST_AS: &[&str] = &["app", "pat", "none"];
/// `review.reply_as`: who posts Axle's replies to PR review threads.
pub const REVIEW_REPLY_AS: &[&str] = &["app", "pat", "agent"];
/// `review.request_message` when nothing sets it.
pub const DEFAULT_REVIEW_REQUEST_MESSAGE: &str = "@codex review";
/// `review.reviewer_login` when nothing sets it: the Codex connector's account.
pub const DEFAULT_REVIEWER_LOGIN: &str = "chatgpt-codex-connector[bot]";
/// The longest `review.request_message`.
pub const MAX_REVIEW_REQUEST_MESSAGE: usize = 500;
/// The help of `review.request_as` past its first sentence, also the row's tooltip.
pub const REVIEW_REQUEST_AS_TIP: &str = "Some review bots, Codex among them, ignore requests \
     posted by an app or bot account. Posting with your own token makes them answer.";
/// `delivery.auto_merge`: `shadow` records what auto-merge would do without merging.
pub const AUTO_MERGE_MODES: &[&str] = &["off", "shadow", "on"];
/// `delivery.release_source`: `auto` is `github_releases` for a `github.com` key, `generic`
/// otherwise.
pub const RELEASE_SOURCES: &[&str] = &["auto", "github_releases", "github_tags", "generic", "none"];
/// `delivery.deploy_source`: `auto` as `RELEASE_SOURCES`.
pub const DEPLOY_SOURCES: &[&str] = &["auto", "github_deployments", "generic", "none"];
/// `delivery.auto_merge_guard`: what the follow-up guard does when the rate is too high.
pub const AUTO_MERGE_GUARD_MODES: &[&str] = &["off", "warn", "pause"];
/// The tiers `delivery.auto_merge_tiers` names.
pub const RISK_TIERS: &[&str] = &["high", "low"];
/// The most globs one `delivery.auto_merge_tiers` list may hold.
pub const MAX_TIER_GLOBS: usize = 200;
/// The most presets one `delivery.auto_merge_tiers` value may name.
pub const MAX_TIER_PRESETS: usize = 20;
/// The most custom presets `delivery.auto_merge_presets` may hold.
pub const MAX_CUSTOM_PRESETS: usize = 50;
/// The longest preset name (past `custom:`).
const MAX_PRESET_NAME: usize = 40;
/// The longest custom preset description.
const MAX_PRESET_DESCRIPTION: usize = 300;
/// The most schedules `work.schedules` may hold.
pub const MAX_SCHEDULES: usize = 50;
/// The longest schedule title and body.
const MAX_SCHEDULE_TITLE: usize = 200;
const MAX_SCHEDULE_BODY: usize = 10_000;
/// The most rules `work.triggers` may hold.
pub const MAX_TRIGGERS: usize = 20;
/// The most entries one trigger's `where`, `contains` or `pick` may hold.
const MAX_TRIGGER_MATCHES: usize = 20;
/// The longest JSON pointer, `contains` substring and `where` value (as JSON) a trigger holds.
const MAX_TRIGGER_POINTER: usize = 200;
/// `work.schedules`' `if_open`: what a slot does while the schedule's last task is still
/// open.
pub const SCHEDULE_IF_OPEN: &[&str] = &["skip", "stack"];
/// The label keys `delivery.pr_labels` may rename: the labels Axle sets, each named as its
/// key by default (`src/delivery/engine/labels.rs`); `agent` renames the prefix of
/// `agent:<harness>`.
pub const PR_LABEL_KEYS: &[&str] = &[
    "axle",
    "feature",
    "bug",
    "performance",
    "refactor",
    "docs",
    "tests",
    "chore",
    "ci",
    "build",
    "security",
    "breaking",
    "release",
    "revert",
    "dependencies",
    "risk:high",
    "risk:low",
    "agent",
    "stacked",
    "auto-merged",
    "dequeued",
];
/// The `high` globs of `delivery.auto_merge_tiers` when nothing sets it: schema, store,
/// credentials, auth, CI, dependencies, release and deployment.
pub const DEFAULT_HIGH_RISK_GLOBS: &[&str] = &[
    "migrations/**",
    "src/store/**",
    "src/delivery/github/credentials.rs",
    "src/auth*/**",
    ".github/**",
    "Cargo.toml",
    "Cargo.lock",
    "deny.toml",
    "release-plz.toml",
    "deploy/**",
    "Dockerfile*",
];
/// `delivery.github_budget_percent` when nothing sets it.
pub const DEFAULT_GITHUB_BUDGET_PERCENT: u8 = 60;
/// `delivery.write_credential`.
pub const WRITE_CREDENTIALS: &[&str] = &["app", "pat"];
pub const IMPORTANCES: &[&str] = &["normal", "high", "urgent"];
/// `work.autonomy`, each mode including the ones before it.
pub const AUTONOMY_MODES: &[&str] = &["off", "resume", "pickup", "chain"];
/// `work.plan_auto_approve`: whether an eligible plan stays manual or how long its veto window lasts.
pub const PLAN_AUTO_APPROVE_MODES: &[&str] = &["off", "immediate", "5m", "15m", "1h"];
/// `work.claim_over_limit`: what `task_claim` with `next` does for a caller at the limit.
pub const CLAIM_OVER_LIMIT: &[&str] = &["warn", "refuse"];
/// `handoff.driver`: the pane drivers a project allows (`none`: always ask the human).
pub const HANDOFF_DRIVERS: &[&str] = &["herdr", "tmux", "none"];
/// The most quiet-hours ranges a scope may set.
pub const MAX_QUIET_RANGES: usize = 8;
/// `done.auto_ack_days` when nothing sets it and `AXL_DONE_AUTO_ACK_DAYS` is unset.
pub const DEFAULT_AUTO_ACK_DAYS: u32 = 7;
/// The longest project key `ui.default_view` may name.
const MAX_PROJECT_KEY: usize = 300;

/// Every key, in the order the Settings page lists them.
pub static KEYS: [KeySpec; 99] = [
    KeySpec {
        key: "ui.default_view",
        label: "Default view",
        help: "Where /ui lands, the board's card layout when you have not picked one, and \
               which project it opens on.",
        kind: Kind::DefaultView,
        per_project: false,
        enforced: true,
        gated: false,
        from_file: false,
        default: || json!({"page": "board", "layout": "full", "project": "all"}),
    },
    KeySpec {
        key: "ui.theme",
        label: "Theme",
        help: "Light, dark, or follow the system setting.",
        kind: Kind::Choice(THEMES),
        per_project: false,
        enforced: true,
        gated: false,
        from_file: false,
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
        gated: false,
        from_file: true,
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
        gated: false,
        from_file: true,
        default: || json!("single"),
    },
    KeySpec {
        key: "ui.usage_display",
        label: "Usage display",
        help: "What a task's usage line shows: tokens, API-equivalent cost, or both.",
        kind: Kind::UsageDisplay,
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!({"show": "both", "currency": "USD"}),
    },
    KeySpec {
        key: "review.max_rounds",
        label: "Review rounds cap",
        help: "Most review rounds on one pull request (each commit the reviewer reviewed; Axle \
               posts the review request for each round after the first). At the cap Axle stops \
               asking, never auto-completes the task, and it goes to Needs you.",
        kind: Kind::Int { min: 1, max: 20 },
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!(5),
    },
    KeySpec {
        key: "review.request_message",
        label: "Review request message",
        help: "The comment Axle posts on a pull request to ask for a review round, such as \
               @codex review, @coderabbitai review or /gemini review. Axle adds a line under \
               it saying it asked on your behalf, with the round and head, and a hidden \
               marker it recognises its requests by.",
        kind: Kind::Text {
            max: MAX_REVIEW_REQUEST_MESSAGE,
        },
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!(DEFAULT_REVIEW_REQUEST_MESSAGE),
    },
    KeySpec {
        key: "review.request_as",
        label: "Post review requests as",
        help: "Who posts the review request: app (the GitHub App, or the write token where \
               there is no App), pat (your own stored token, else AXL_GITHUB_MERGE_TOKEN), or \
               none (turn off review requests and prompts to post them). Some review bots, \
               Codex among them, ignore requests posted by an app or bot account. Posting with \
               your own token makes them answer. With pat and no token, Axle posts with the App \
               and says so in the comment.",
        kind: Kind::Choice(REVIEW_REQUEST_AS),
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!("app"),
    },
    KeySpec {
        key: "review.reply_as",
        label: "Post review replies as",
        help: "Who posts replies to review threads: app (the GitHub App, or the write token where there is no App), pat (your own stored token, else AXL_GITHUB_MERGE_TOKEN), or agent (the agent posts with its own GitHub login). This is independent of review.request_as.",
        kind: Kind::Choice(REVIEW_REPLY_AS),
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!("app"),
    },
    KeySpec {
        key: "review.reviewer_login",
        label: "Reviewer account",
        help: "The GitHub account whose review answers a review request and counts as a \
               round; reviews and receipts from other accounts do not. With or without [bot].",
        kind: Kind::Login,
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!(DEFAULT_REVIEWER_LOGIN),
    },
    KeySpec {
        key: "review.first_round_wait",
        label: "First round wait",
        help: "Minutes Axle waits for the reviewer's own first round on a pull request that is \
               ready for review and whose CI is not failing, counted from when it was opened \
               or marked ready. With no round by then, Axle requests round 1. When the \
               reviewer replies without reviewing (a setup message, a usage limit, an error), \
               Axle requests round 1 at once.",
        kind: Kind::Int { min: 1, max: 240 },
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!(15),
    },
    KeySpec {
        key: "review.blocking_severity",
        label: "Blocking severity",
        help: "Review findings at this severity or worse must be fixed before merge; agents file \
               the rest as follow-up subtasks.",
        kind: Kind::Choice(SEVERITIES),
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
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
        gated: true,
        from_file: true,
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
        gated: true,
        from_file: true,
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
        gated: true,
        from_file: true,
        default: || json!("auto"),
    },
    KeySpec {
        key: "review.source",
        label: "Review source",
        help: "Where a pull request's review may come from. github: only the reviewer account's \
               rounds on GitHub. local: Axle queues a review job for each head at once, and an \
               axl reviewer worker on another machine runs it and posts a receipt. either: \
               the reviewer account first, then a review job when it has not reviewed the head \
               within the first round wait.",
        kind: Kind::Choice(REVIEW_SOURCES),
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!("github"),
    },
    KeySpec {
        key: "guardrails.enforce",
        label: "Guardrail checks",
        help: "What task_complete does when the task's pushed head has no passing or \
               overridden axl check result: off completes it, warn completes it and adds a \
               thread note, block refuses it until axl check passes or a rule is overridden \
               with a reason. Tasks with no recorded push are never held.",
        kind: Kind::Choice(GUARDRAIL_MODES),
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!("off"),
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
        gated: true,
        from_file: true,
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
        gated: true,
        from_file: true,
        default: || json!(true),
    },
    KeySpec {
        key: "delivery.retarget_stacked",
        label: "Retarget stacked PRs after merge",
        help: "When a parent PR merges, change an open stacked child to target the parent's base branch if GitHub has not retargeted it already. Requires a write credential: the GitHub App installed on the repository, a stored merge token, or AXL_GITHUB_MERGE_TOKEN.",
        kind: Kind::Bool,
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!(true),
    },
    KeySpec {
        key: "delivery.auto_restack",
        label: "Restack stacked PRs automatically",
        help: "When a stacked parent PR is force-pushed, rebase each child PR onto the \
               parent's new head with the write credential, but only when the child's own \
               commits touch no path the parent's rewrite changed, and push it only if the \
               child's branch is still at the head Axle last saw. Otherwise the child's owner \
               gets the restack note as before. off, shadow (the default: record on the Engine \
               page what it would do, pushing nothing) or on.",
        kind: Kind::Choice(AUTO_MERGE_MODES),
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!("shadow"),
    },
    KeySpec {
        key: "delivery.register_stacks",
        label: "Register stacked PRs as GitHub stacks",
        help: "When an open PR targets another open PR's branch, register the chain down to \
               the default branch as a GitHub stack (create it, add to it, or unstack a stack \
               that no longer matches). Requires a write credential with Pull requests: write; \
               without one the task thread gets the gh stack commands.",
        kind: Kind::Bool,
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!(true),
    },
    KeySpec {
        key: "delivery.write_credential",
        label: "Write credential",
        help: "Which GitHub credential writes and merges in this project's repository: app \
               uses the GitHub App when it is installed there, else a token; pat always uses \
               a token (for branch rules that let only named people merge).",
        kind: Kind::Choice(WRITE_CREDENTIALS),
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!("app"),
    },
    KeySpec {
        key: "delivery.engine_rules",
        label: "Delivery engine rules",
        help: "Whether the delivery engine acts for an embedder's own rule: engine (it acts) \
               or shadow (it records what it would do; the default). Built-in rules always run \
               on the engine and an entry for one is ignored; poller, a word from before the \
               old GitHub poller was removed, reads as shadow. Enter rule=owner pairs, such as \
               acme.ping=engine.",
        kind: Kind::EngineRules,
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!({}),
    },
    KeySpec {
        key: "delivery.github_budget_percent",
        label: "GitHub budget share",
        help: "Percent of each GitHub credential's rate budget the delivery engine may spend \
               per rate-limit window, counted from what GitHub reports left when the window \
               starts. Projects whose repositories share a credential (one App installation, \
               one token) share its budget: the lowest value among them applies. A change \
               applies from the engine's next request, without a restart.",
        kind: Kind::Int { min: 1, max: 100 },
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!(DEFAULT_GITHUB_BUDGET_PERCENT),
    },
    KeySpec {
        key: "delivery.auto_merge",
        label: "Auto-merge",
        help: "Whether Axle merges a pull request by itself once every gate passes (the task is \
               delivering with no open subtasks, the configured reviewer approved, CI is green \
               on the head, main is not red, the change is low risk and it is not a release \
               pull request): off (the default), shadow (record what it would merge, merging \
               nothing) or on. Turn on shadow first and read the Engine page's decisions.",
        kind: Kind::Choice(AUTO_MERGE_MODES),
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!("off"),
    },
    KeySpec {
        key: "delivery.merge_queue_attempts",
        label: "Merge queue admission attempts",
        help: "How many times auto-merge asks GitHub to admit a PR or stack before showing \
               the refusal in Needs you and waiting 30 minutes. Includes the first attempt. \
               Explicit permission, rule and configuration refusals appear immediately.",
        kind: Kind::Int { min: 1, max: 20 },
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!(3),
    },
    KeySpec {
        key: "delivery.auto_merge_tiers",
        label: "Auto-merge risk tiers",
        help: "Which changed paths make a pull request high or low risk; auto-merge only \
               merges low-risk ones. A path matching a high glob is high even when a low glob \
               matches too, a path matching neither takes the default, and a renamed file \
               counts with both its old and new path. Presets add their globs: built-in \
               (rust, node, react, nextjs, laravel, helm, terraform, docs) or yours \
               (custom:name, from Auto-merge presets). Several merge into one: every glob \
               counts, and the default is high if any of them says high. On this page each \
               list is one glob per line; the value is {\"presets\": [names], \"high\": \
               [globs], \"low\": [globs], \"default\": \"high\" or \"low\"}, at most 200 globs \
               per list.",
        kind: Kind::RiskTiers,
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!({"high": DEFAULT_HIGH_RISK_GLOBS, "low": [], "default": "high"}),
    },
    KeySpec {
        key: "delivery.auto_merge_presets",
        label: "Auto-merge presets",
        help: "Your own auto-merge risk-tier presets, which a project's risk tiers name as \
               custom:name next to the built-in ones. The value is {\"name\": \
               {\"description\": text, \"high\": [globs], \"low\": [globs], \"default\": \
               \"high\" or \"low\"}}, at most 50 presets; a name is lowercase letters, digits, \
               - and _. A project naming a preset that no longer exists treats every path as \
               high risk.",
        kind: Kind::RiskPresets,
        per_project: false,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!({}),
    },
    KeySpec {
        key: "delivery.pr_labels",
        label: "Pull request labels",
        help: "Whether Axle labels linked pull requests: shadow (the default, records the \
               labels it would apply) or live (creates and reconciles Axle-owned labels; \
               requires Issues: write). Optional names let this project use its own label \
               names. On this page, one key = Name per line; a key not listed keeps its default name, \
               which is the key itself: axle, feature, bug, performance, refactor, docs, \
               tests, chore, ci, build, security, breaking, release, revert, dependencies, \
               risk:high, risk:low, stacked, auto-merged (on a PR auto-merge merges or \
               queues; removed if it leaves the queue unmerged), dequeued (kept once a PR \
               leaves the merge queue unmerged), and agent, the prefix of agent:<harness>.",
        kind: Kind::LabelPolicy,
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!({"mode": "shadow", "names": {}}),
    },
    KeySpec {
        key: "delivery.pr_checklist",
        label: "PR verification checklist",
        help: "Keep a verification checklist in each linked pull request's body: specs, \
               guardrails, local review, CI and review threads at the PR's head, between \
               the axl:verification markers (appended once when the body has none; never \
               put back once removed). Cosmetic: no gate reads it. Requires a write \
               credential with Pull requests: write.",
        kind: Kind::Bool,
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!(true),
    },
    KeySpec {
        key: "delivery.pr_checklist_items",
        label: "PR checklist extra items",
        help: "Your own items for the PR verification checklist, after Axle's: a JSON list \
               of {\"id\", \"text\", \"reset_on_push\"}. An id is lowercase letters, digits \
               and -, unique; text is at most 120 characters; at most 20 items. They start \
               unticked; a tick someone makes on the PR is kept, across pushes too unless \
               reset_on_push is true. An item with \"check\": \"extension:<name>\" is \
               ticked only by that extension, per head (POST /v1/engine/actions, kind \
               axle.pr_checklist_item); a tick someone makes on it is not kept.",
        kind: Kind::ChecklistItems,
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!([]),
    },
    KeySpec {
        key: "delivery.auto_merge_release_prs",
        label: "Auto-merge release PRs",
        help: "Let auto-merge merge release pull requests (release-plz and the like) too. Off \
               by default: a release goes out when you merge it.",
        kind: Kind::Bool,
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!(false),
    },
    KeySpec {
        key: "delivery.triage_unlinked_prs",
        label: "Triage unlinked PRs",
        help: "Open a \"Triage PR #N\" task for each open pull request in the project's repo \
               that no task holds, so an agent links it to its task or creates one. Drafts, \
               bot and release PRs are skipped; at most 3 triage tasks are open at once. Off \
               by default.",
        kind: Kind::Bool,
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!(false),
    },
    KeySpec {
        key: "delivery.approval_max_growth",
        label: "Approval growth allowance",
        help: "How much a high-risk pull request you approved may grow, in percent of its \
               changed lines at approval, before auto-merge asks you again; 25 by default. \
               Growth of 20 lines or less never asks again, and a change outside the \
               approved files and declared paths always does.",
        kind: Kind::Int { min: 0, max: 1000 },
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!(25),
    },
    KeySpec {
        key: "delivery.auto_merge_paused",
        label: "Pause auto-merge",
        help: "Stop auto-merge in every project at once, whatever each project sets: it merges \
               nothing, and each decision records that it is paused.",
        kind: Kind::Bool,
        per_project: false,
        enforced: true,
        gated: false,
        from_file: false,
        default: || json!(false),
    },
    KeySpec {
        key: "delivery.auto_merge_guard",
        label: "Auto-merge follow-up guard",
        help: "What Axle does when the project's follow-up rate (merges reverted or fixed \
               forward within seven days, per 1,000 merges over the last 30 days) goes above \
               delivery.auto_merge_guard_rate with at least \
               delivery.auto_merge_guard_min_merges merges: warn (the default) leaves you a \
               note in Needs you; pause also turns on Pause auto-merge; off does nothing. It \
               acts once per rise: after you resume it waits for another follow-up. Only \
               projects whose auto-merge is not off are watched.",
        kind: Kind::Choice(AUTO_MERGE_GUARD_MODES),
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!("warn"),
    },
    KeySpec {
        key: "delivery.auto_merge_guard_rate",
        label: "Follow-up guard threshold",
        help: "Follow-ups per 1,000 merges above which the auto-merge follow-up guard acts; \
               200 (one merge in five reverted or fixed forward) by default.",
        kind: Kind::Int { min: 1, max: 1000 },
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!(200),
    },
    KeySpec {
        key: "delivery.auto_merge_guard_min_merges",
        label: "Follow-up guard minimum merges",
        help: "The fewest merges in the guard's 30-day window before it judges the rate at \
               all; fewer and it never acts. 20 by default.",
        kind: Kind::Int { min: 5, max: 1000 },
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!(20),
    },
    KeySpec {
        key: "delivery.stages",
        label: "Delivery stages",
        help: "The stages a task passes after its agent completes it: in_pr, merged, \
               released and deployed, in that order; a task is done at the last one. None by \
               default: a task is done when its agent completes it.",
        kind: Kind::Stages,
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!([]),
    },
    KeySpec {
        key: "delivery.release_source",
        label: "Release source",
        help: "Where Axle learns a merged change was released: github_releases, github_tags, \
               generic (axl report and the signed webhook only) or none. auto, the default, \
               is GitHub releases for a github.com project and generic otherwise.",
        kind: Kind::Choice(RELEASE_SOURCES),
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!("auto"),
    },
    KeySpec {
        key: "delivery.tag_pattern",
        label: "Tag prefix",
        help: "Only tags and releases matching this prefix count (v*, web-v*): at most 64 \
               characters of A-Z a-z 0-9 . _ / - with an optional * at the end. Blank, the \
               default, counts every tag.",
        kind: Kind::TagPattern,
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!(""),
    },
    KeySpec {
        key: "delivery.deploy_source",
        label: "Deploy source",
        help: "Where Axle learns a release was deployed: github_deployments, generic (axl \
               report and the signed webhook only) or none. auto, the default, is GitHub \
               deployments for a github.com project and generic otherwise.",
        kind: Kind::Choice(DEPLOY_SOURCES),
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!("auto"),
    },
    KeySpec {
        key: "delivery.required_environment",
        label: "Required environment",
        help: "The environment a deployment must reach for a task to count as deployed; \
               production by default. At most 64 characters of A-Z a-z 0-9 . _ -.",
        kind: Kind::Environment,
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!("production"),
    },
    KeySpec {
        key: "work.auto_start_peer_requests",
        label: "Auto-start peer requests",
        help: "Work requests from other agents start without waiting for your approval.",
        kind: Kind::Bool,
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!(false),
    },
    KeySpec {
        key: "work.wake_on_new_task",
        label: "Wake agents for new tasks",
        help: "A new open task wakes the live sessions of the project's agents that may claim \
               it: the one with the most subscription headroom first, the others if it has \
               not claimed it within 2 minutes (busy ones when their turn ends); the first to \
               claim it wins.",
        kind: Kind::Bool,
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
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
        gated: false,
        from_file: true,
        default: || json!({"ranges": [], "human_mail_only": false}),
    },
    KeySpec {
        key: "work.schedules",
        label: "Recurring tasks",
        help: "Tasks this project creates on a schedule, in the server's local time. The \
               value is {\"name\": {\"title\", \"body\", \"when\", \"if_open\", \
               \"start_now\", \"priority\", \"job\"}}, at most 50; a name is lowercase letters, digits, \
               - and _. when is a preset (daily 09:00, weekly mon 09:00, monthly 1 09:00, days \
               1 to 28) or a cron expression of 5 fields (minute hour day-of-month month \
               day-of-week, with *, lists, ranges a-b and steps /n). if_open: skip (the \
               default) creates nothing while the last one is still open, stack creates \
               another. start_now routes the task at once; priority is low, normal (the \
               default), high or urgent. job (optional, per project) names a standing job of \
               the project: while it is enabled, its tasks get its pin and instructions. Slots missed while the server was down make one \
               task, not one each. Across a daylight-saving change a run can be an hour off.",
        kind: Kind::Schedules,
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!({}),
    },
    KeySpec {
        key: "work.triggers",
        label: "Event triggers",
        help: "Rules that turn an event into a plan-first task in this project. The value is \
               {\"name\": {\"on\", \"title\", \"body\", \"key\", \"where\", \"contains\", \
               \"pick\", \"priority\", \"job\", \"min_severity\"}}, at most 20; a name is lowercase letters, \
               digits, - and _. on: webhook (an event POSTed, signed, to the project's task \
               hook); ci_failed (the repo's default branch going red; only title, body, priority \
               and job); security_alert watches Dependabot and code scanning alerts and accepts \
               min_severity low, medium, high or critical. key, \
               where, contains and pick take JSON pointers (/issue/id): where maps a pointer \
               to the value it must equal, contains to a substring it must hold, key says \
               which events are the same thing (one open task each; later ones post on it), \
               pick lists values copied into the body as untrusted data. Rules are tried in \
               name order; the first match wins. priority is low, normal (the default) or \
               high. job (optional) names a standing job of the project.",
        kind: Kind::Triggers,
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!({}),
    },
    KeySpec {
        key: "work.require_plan_default",
        label: "Plan first by default",
        help: "Tasks agents create without saying otherwise require a plan you approve before \
               work starts. Steps under a task whose plan you approved are covered by it.",
        kind: Kind::Bool,
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!(false),
    },
    KeySpec {
        key: "work.planning_model",
        label: "Planning model",
        help: "The model a plan you approve is written on, per harness: the agent drafts it in \
               a subagent on this model, whatever model it runs itself. A harness not listed, \
               or best, uses the best model its machine reports (claude-code: the highest of \
               mythos, fable, opus, sonnet and haiku, else fable; codex: the app-server's \
               default; others: the agent's most capable model). On this page, one harness = \
               model per line.",
        kind: Kind::PlanningModels,
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!({}),
    },
    KeySpec {
        key: "work.stall_minutes",
        label: "Stall after",
        help: "Minutes without activity before a subagent or a claimed task shows in Needs you \
               as stalled.",
        kind: Kind::Int { min: 5, max: 240 },
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!(30),
    },
    KeySpec {
        key: "work.stall_release_hours",
        label: "Release quiet holders after",
        help: "Hours a blocked task's holder may go without a tool call before Axle releases \
               the task for another agent; a review or delivering task too, once its PR \
               conflicts or fails CI. Never a task waiting on you or on another task, and \
               never one with unpushed work (Axle tells you instead). 0 turns it off.",
        kind: Kind::Int { min: 0, max: 720 },
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!(24),
    },
    KeySpec {
        key: "work.fruitless_release_limit",
        label: "Park after fruitless releases",
        help: "Times in a row agents may claim a task and release it with no work in between \
               (no plan, PR, declared paths, check or block, and no edit or reply from you) \
               before Axle moves it to the backlog and asks you in Needs you. Start routes it \
               again. 0 turns it off.",
        kind: Kind::Int { min: 0, max: 50 },
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!(3),
    },
    KeySpec {
        key: "work.share_followups",
        label: "Share PR follow-ups",
        help: "When a task's pull request holds all of its work and its owner has been busy, \
               quiet or offline for the grace below, review findings, failing CI, conflicts \
               and restacks on it become a follow-up subtask any agent of the project may \
               claim. The owner is still told, as before.",
        kind: Kind::Bool,
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!(true),
    },
    KeySpec {
        key: "work.followup_owner_grace",
        label: "Follow-up owner grace",
        help: "Minutes a task's owner may be busy, quiet or offline before a fix its pull \
               request needs becomes a follow-up subtask other agents may claim.",
        kind: Kind::Int { min: 1, max: 240 },
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!(5),
    },
    KeySpec {
        key: "work.task_nesting_limit",
        label: "Agent task nesting limit",
        help: "Maximum child-task nesting depth agents may create. The default is four; only \
               the owner may raise it.",
        kind: Kind::Int { min: 1, max: 16 },
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!(4),
    },
    // ------------------------------------------------------------ autonomy
    KeySpec {
        key: "work.autonomy",
        label: "Autonomy",
        help: "Whether Axle keeps this project's agents working on their own: resume wakes an \
               idle agent holding an unfinished task and, after the nudges below with no \
               progress, also shows it to you; pick up also routes the next open task \
               (highest priority first) that has sat unclaimed to an idle agent holding \
               nothing; chain also hands an agent \
               the next task as soon as it finishes one. Limits, quiet hours, plans and review \
               caps still hold.",
        kind: Kind::Choice(AUTONOMY_MODES),
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!("off"),
    },
    KeySpec {
        key: "work.plan_auto_approve",
        label: "Automatic plan approval",
        help: "Whether eligible small plans are approved immediately or after an owner veto \
               window. Every active choice uses the same eligibility checks.",
        kind: Kind::Choice(PLAN_AUTO_APPROVE_MODES),
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!("off"),
    },
    KeySpec {
        key: "work.plan_low",
        label: "Low-risk plan paths",
        help: "Extra path globs that count as low risk for automatic plan approval only, one \
               per line, at most 200. They never change how a pull request is tiered. Every \
               declared path needs an explicit low match here or in the auto-merge risk \
               tiers; a high-risk match always wins.",
        kind: Kind::Globs,
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!([]),
    },
    KeySpec {
        key: "work.autonomy_idle_minutes",
        label: "Autonomy idle time",
        help: "Minutes an agent must be idle before autonomy nudges it or routes it a task.",
        kind: Kind::Int { min: 5, max: 240 },
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!(15),
    },
    KeySpec {
        key: "work.autonomy_max_nudges",
        label: "Autonomy nudges before flagging",
        help: "Nudges without progress (a status change, declared paths or a push to its pull \
               request) after which the task shows in Needs you. Autonomy keeps nudging it.",
        kind: Kind::Int { min: 1, max: 10 },
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!(3),
    },
    KeySpec {
        key: "work.autonomy_reminder_minutes",
        label: "Autonomy turn reminder cooldown",
        help: "Minimum minutes between end-of-turn reminders for a session.",
        kind: Kind::Int { min: 1, max: 240 },
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!(15),
    },
    KeySpec {
        key: "work.autonomy_busy_minutes",
        label: "Autonomy busy silence",
        help: "Minutes without tool activity before a busy session gets an informational hint.",
        kind: Kind::Int { min: 1, max: 240 },
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!(15),
    },
    KeySpec {
        key: "work.autonomy_limit_percent",
        label: "Autonomy stops at",
        help: "Percent of a subscription account's 5-hour or weekly limit at which autonomy \
               stops waking its sessions until that window resets, leaving the rest to you.",
        kind: Kind::Int { min: 50, max: 100 },
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!(80),
    },
    KeySpec {
        key: "work.claim_over_limit",
        label: "Claiming the next task at the limit",
        help: "What task_claim with next does when the caller's subscription account is at \
               the limit above: warn (claim it and say so) or refuse (claim nothing). \
               Claiming a task by id only ever warns.",
        kind: Kind::Choice(CLAIM_OVER_LIMIT),
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!("warn"),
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
        gated: true,
        from_file: true,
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
        gated: true,
        from_file: true,
        default: || json!(0),
    },
    KeySpec {
        key: "work.max_parallel_builds",
        label: "Parallel builds",
        help: "Most builds (live claimed tasks; a plan being drafted does not count) one \
               session is given at once, and autonomy's busy-session limit per machine.",
        kind: Kind::Int { min: 1, max: 16 },
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!(3),
    },
    KeySpec {
        key: "work.max_parallel_plans",
        label: "Parallel plans",
        help: "Most plans (live planning leases; a submitted plan waiting on you does not \
               count) one session is drafting and still given a task that needs a plan. The \
               build cap does not apply to those.",
        kind: Kind::Int { min: 1, max: 16 },
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!(2),
    },
    KeySpec {
        key: "tasks.duplicate_min_score",
        label: "Duplicate warning bar",
        help: "The lowest score, from 0 to 1, at which task_create and task_request warn of a \
               possible duplicate. 0.5 by default; higher warns less often.",
        kind: Kind::Float { min: 0.0, max: 1.0 },
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!(crate::service::duplicates::MIN_SCORE),
    },
    KeySpec {
        key: "done.auto_ack_days",
        label: "Auto-ack done after",
        help: "Days before finished work leaves the Done column on its own; 0 turns it off.",
        kind: Kind::Int { min: 0, max: 90 },
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!(auto_ack_fallback().unwrap_or(DEFAULT_AUTO_ACK_DAYS)),
    },
    KeySpec {
        key: "needs_you.min_importance",
        label: "Needs you threshold",
        help: "The least important mail that shows in Needs you.",
        kind: Kind::Choice(IMPORTANCES),
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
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
        gated: false,
        from_file: true,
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
        gated: false,
        from_file: true,
        default: || json!(6),
    },
    KeySpec {
        key: "needs_you.question_stale_days",
        label: "Human questions stale after",
        help: "Show a stale marker after this many days without an answer; never changes a task or sends a reminder.",
        kind: Kind::Choice(&["never", "3", "5", "7", "14"]),
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!("never"),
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
        gated: false,
        from_file: true,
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
        gated: false,
        from_file: true,
        default: || json!(70),
    },
    KeySpec {
        key: "handoff.on_context",
        label: "Hand off when context fills",
        help: "Ask for a handoff when the context reaches the threshold above.",
        kind: Kind::Bool,
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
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
        gated: false,
        from_file: true,
        default: || json!(false),
    },
    KeySpec {
        key: "harness.codex.opening_prompt",
        label: "Codex opening prompt",
        help: "The prompt `axl codex` and fresh SessionStart hooks use to orient Codex and offer available tasks.",
        kind: Kind::Text { max: 2000 },
        per_project: false,
        enforced: true,
        gated: false,
        from_file: false,
        default: || json!(crate::hook::CODEX_OPENING_PROMPT),
    },
    KeySpec {
        key: "handoff.driver",
        label: "Reset with",
        help: "What clears a session in place after its handoff is saved. Without one, Axle \
               asks you to type /clear.",
        kind: Kind::Choice(HANDOFF_DRIVERS),
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!("herdr"),
    },
    KeySpec {
        key: "agent.instructions",
        label: "Agent instructions",
        help: "Text every agent session receives at start and in whoami, after Axle's own \
               rules. A project's text is added after yours, under its own heading; it does \
               not replace it. At most 4,000 bytes each.",
        kind: Kind::Instructions,
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!(""),
    },
    KeySpec {
        key: "knowledge.embeddings_provider",
        label: "Knowledge search embeddings",
        help: "Which embeddings service ranks knowledge_list searches by meaning as well as by \
               keyword. Off: keyword search only. openai is any OpenAI-compatible \
               /v1/embeddings endpoint (OpenAI, OpenRouter, TEI); bedrock is AWS Bedrock with \
               access keys. Store the key with PUT /v1/admin/findings/embeddings/<provider>/key.",
        kind: Kind::Choice(crate::service::embeddings::PROVIDERS),
        per_project: false,
        enforced: true,
        gated: false,
        from_file: false,
        default: || {
            json!(
                EMBEDDINGS_PROVIDER
                    .get()
                    .map(String::as_str)
                    .unwrap_or("off")
            )
        },
    },
    KeySpec {
        key: "knowledge.embeddings_endpoint",
        label: "Embeddings endpoint",
        help: "The service's base URL, such as https://openrouter.ai/api or \
               http://tei:8080. auto: https://api.openai.com for openai, \
               https://bedrock-runtime.<region>.amazonaws.com for bedrock.",
        kind: Kind::Text { max: 500 },
        per_project: false,
        enforced: true,
        gated: false,
        from_file: false,
        default: || {
            json!(
                EMBEDDINGS_ENDPOINT
                    .get()
                    .map(String::as_str)
                    .unwrap_or("auto")
            )
        },
    },
    KeySpec {
        key: "knowledge.embeddings_model",
        label: "Embeddings model",
        help: "The model id the service embeds with. auto: text-embedding-3-small for openai, \
               amazon.titan-embed-text-v2:0 for bedrock. Changing it re-embeds every note and doc \
               in the background.",
        kind: Kind::Text { max: 200 },
        per_project: false,
        enforced: true,
        gated: false,
        from_file: false,
        default: || json!(EMBEDDINGS_MODEL.get().map(String::as_str).unwrap_or("auto")),
    },
    KeySpec {
        key: "knowledge.embeddings_region",
        label: "Bedrock region",
        help: "The AWS region Bedrock is called in (bedrock only).",
        kind: Kind::Text { max: 50 },
        per_project: false,
        enforced: true,
        gated: false,
        from_file: false,
        default: || json!("us-east-1"),
    },
    KeySpec {
        key: "fleet.default_harness",
        label: "Fleet harness",
        help: "The harness Run on fleet starts when you do not pick one.",
        kind: Kind::Choice(&crate::shared::fleet::HARNESSES),
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!("claude-code"),
    },
    KeySpec {
        key: "fleet.node",
        label: "Fleet node",
        help: "The node Run on fleet places this project's runs on. Blank: any node. A name \
               typed into Run on fleet wins.",
        kind: Kind::NodeName,
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!(""),
    },
    KeySpec {
        key: "fleet.labels",
        label: "Fleet labels",
        help: "Labels a node must carry to run this project's runs, such as arm64 or \
               executor:docker. Empty: any node. Labels typed into Run on fleet win.",
        kind: Kind::Labels,
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!([]),
    },
    KeySpec {
        key: "fleet.auto_dispatch",
        label: "Fleet automatic dispatch",
        help: "When autonomy picks up or chains a task and no idle session can take it, Axle \
               queues a fleet run on the project's fleet harness instead, under autonomy's own \
               gates. Off: only Run on fleet queues runs.",
        kind: Kind::Bool,
        per_project: true,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!(false),
    },
    KeySpec {
        key: "fleet.max_runtime_minutes",
        label: "Fleet run time limit",
        help: "Minutes a fleet run may take before Axle stops it as timed out.",
        kind: Kind::Int { min: 10, max: 1440 },
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!(120),
    },
    KeySpec {
        key: "fleet.max_retries",
        label: "Fleet retries",
        help: "How often Axle queues a fleet run again after its node went quiet (a lost run). \
               A failed or timed-out run is not retried.",
        kind: Kind::Int { min: 0, max: 5 },
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!(1),
    },
    KeySpec {
        key: "fleet.unclaimed_alert_minutes",
        label: "Unclaimed fleet run alert",
        help: "Minutes a queued fleet run may wait for a node before Needs you says why.",
        kind: Kind::Int { min: 1, max: 1440 },
        per_project: true,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!(10),
    },
    KeySpec {
        key: "fleet.keep_workdir_hours",
        label: "Keep fleet work folders",
        help: "Hours a node keeps a finished run's clone before deleting it (0: delete at once).",
        kind: Kind::Int { min: 0, max: 720 },
        per_project: false,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!(24),
    },
    KeySpec {
        key: "fleet.log_retention_days",
        label: "Fleet log retention",
        help: "Days Axle keeps fleet run logs.",
        kind: Kind::Int { min: 1, max: 365 },
        per_project: false,
        enforced: true,
        gated: false,
        from_file: true,
        default: || json!(14),
    },
    KeySpec {
        key: "sources.trusted_owners",
        label: "Trusted source owners",
        help: "GitHub owners whose agent context sources may use the auto update policy. \
               Other sources with auto policy get a review card for each update, as the \
               official marketplace's does when an update is more than a markdown edit.",
        kind: Kind::Labels,
        per_project: false,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!([]),
    },
    KeySpec {
        key: "registry.official",
        label: "Official marketplace",
        help: "on: every workspace subscribes to the official marketplace (registry.official_repo) \
               as an agent context source. Nothing from it is served or installed until you \
               approve its pinned commit. off: it is not subscribed, and a subscription to it \
               that was never approved is removed.",
        kind: Kind::Choice(&["on", "off"]),
        per_project: false,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!("on"),
    },
    KeySpec {
        key: "registry.official_repo",
        label: "Official marketplace repository",
        help: "The GitHub repository (owner/repo) Axle treats as the official marketplace: \
               its entries are labelled official, and the others untrusted.",
        kind: Kind::Text { max: 140 },
        per_project: false,
        enforced: true,
        gated: true,
        from_file: true,
        default: || json!(crate::service::sources::OFFICIAL_MARKETPLACE_REPO),
    },
];

/// The registered key `key`.
pub fn spec(key: &str) -> Option<&'static KeySpec> {
    KEYS.iter().find(|s| s.key == key)
}

/// The knowledge embeddings defaults' environment names.
pub const EMBEDDINGS_ENV: [&str; 3] = [
    "AXL_KNOWLEDGE_EMBEDDINGS_PROVIDER",
    "AXL_KNOWLEDGE_EMBEDDINGS_ENDPOINT",
    "AXL_KNOWLEDGE_EMBEDDINGS_MODEL",
];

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

static EMBEDDINGS_PROVIDER: OnceLock<String> = OnceLock::new();
static EMBEDDINGS_ENDPOINT: OnceLock<String> = OnceLock::new();
static EMBEDDINGS_MODEL: OnceLock<String> = OnceLock::new();

fn embeddings_fallback_from(get: impl FnMut(&str) -> Option<String>) -> [Option<String>; 3] {
    embeddings_fallback_from_env(get)
}

fn embeddings_fallback_from_env(
    mut get: impl FnMut(&str) -> Option<String>,
) -> [Option<String>; 3] {
    let mut read = |name: &str| get(name);
    let provider = read(EMBEDDINGS_ENV[0])
        .filter(|v| crate::service::embeddings::PROVIDERS.contains(&v.as_str()));
    let endpoint = read(EMBEDDINGS_ENV[1]).filter(|v| !v.trim().is_empty());
    let model = read(EMBEDDINGS_ENV[2]).filter(|v| !v.trim().is_empty());
    [provider, endpoint, model]
}

/// Read environment-backed defaults for knowledge embeddings.
pub fn embeddings_fallback_from_env_vars() -> [Option<String>; 3] {
    embeddings_fallback_from(|name| std::env::var(name).ok())
}

/// Set environment-backed built-in defaults for the optional Helm TEI deployment.
pub fn set_embeddings_fallback(
    provider: Option<String>,
    endpoint: Option<String>,
    model: Option<String>,
) {
    if let Some(v) =
        provider.filter(|v| crate::service::embeddings::PROVIDERS.contains(&v.as_str()))
    {
        let _ = EMBEDDINGS_PROVIDER.set(v);
    }
    if let Some(v) = endpoint.filter(|v| !v.trim().is_empty()) {
        let _ = EMBEDDINGS_ENDPOINT.set(v);
    }
    if let Some(v) = model.filter(|v| !v.trim().is_empty()) {
        let _ = EMBEDDINGS_MODEL.set(v);
    }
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
    #[error("{0} is locked by the workspace repo's axle.toml")]
    Locked(&'static str),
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

fn usage_display(v: &Value) -> Result<Value, String> {
    let o = object(v, &["show", "currency"])?;
    let show = field(o, "show", USAGE_SHOW)?;
    let currency = field(o, "currency", CURRENCIES)?;
    Ok(json!({"show": show, "currency": currency}))
}

/// The owners `delivery.engine_rules` accepts.
pub const ENGINE_OWNERS: &[&str] = &["poller", "shadow", "engine"];
/// The most rules `delivery.engine_rules` may name.
pub const MAX_ENGINE_RULES: usize = 64;
/// The longest rule id `delivery.engine_rules` accepts.
const MAX_RULE_ID: usize = 64;

/// Whether `id` looks like a rule id: lowercase ASCII letters, digits, `_`, `.` and `-`.
pub fn rule_id_ok(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_RULE_ID
        && id.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-')
        })
}

fn engine_rules(v: &Value) -> Result<Value, String> {
    let o = v
        .as_object()
        .ok_or_else(|| "must be an object of rule ids to poller, shadow or engine".to_string())?;
    if o.len() > MAX_ENGINE_RULES {
        return Err(format!("may name at most {MAX_ENGINE_RULES} rules"));
    }
    let mut out = Map::new();
    for (rule, owner) in o {
        if !rule_id_ok(rule) {
            return Err(format!("has a rule id {rule:?} that is not a rule id"));
        }
        let owner = choice(owner, ENGINE_OWNERS).map_err(|why| format!("{rule} {why}"))?;
        out.insert(rule.clone(), owner);
    }
    Ok(Value::Object(out))
}

/// `delivery.auto_merge_tiers`: both lists of globs normalised as task paths are
/// (`store::reservations`), duplicates dropped, order kept.
fn risk_tiers(v: &Value) -> Result<Value, String> {
    // `presets` is optional: checked apart, then the rest must be exactly the three fields.
    let presets = match v.get("presets") {
        Some(p) => preset_names(p)?,
        None => vec![],
    };
    let mut rest = v.clone();
    if let Some(o) = rest.as_object_mut() {
        o.remove("presets");
    }
    let o = object(&rest, &["high", "low", "default"])?;
    let mut lists = Map::new();
    for name in ["high", "low"] {
        let globs = o[name]
            .as_array()
            .ok_or_else(|| format!("{name} must be a list of globs"))?;
        if globs.len() > MAX_TIER_GLOBS {
            return Err(format!(
                "{name} may hold at most {MAX_TIER_GLOBS} globs (got {})",
                globs.len()
            ));
        }
        let mut out: Vec<String> = Vec::with_capacity(globs.len());
        for g in globs {
            let g = g
                .as_str()
                .ok_or_else(|| format!("{name} must hold only glob strings, not {g}"))?;
            let normal = crate::store::normalize_paths(&[g.to_string()])
                .map_err(|e| format!("{name} has a bad glob: {e}"))?
                .remove(0);
            if !out.contains(&normal) {
                out.push(normal);
            }
        }
        lists.insert(name.to_string(), json!(out));
    }
    let default = field(o, "default", RISK_TIERS)?;
    lists.insert("default".to_string(), default);
    // Kept out when empty, so a value without presets reads as it always has.
    if !presets.is_empty() {
        lists.insert("presets".to_string(), json!(presets));
    }
    Ok(Value::Object(lists))
}

/// A preset name: lowercase letters, digits, `-` and `_`, starting with a letter or digit.
fn preset_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_PRESET_NAME
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
        && !name.starts_with(['-', '_'])
}

/// The `presets` of a `delivery.auto_merge_tiers` value: built-in names or `custom:<name>`,
/// duplicates dropped, order kept. Whether each exists is decided when read (a missing one
/// makes every path high risk), since a release or a delete can remove one later.
fn preset_names(v: &Value) -> Result<Vec<String>, String> {
    let names = v
        .as_array()
        .ok_or_else(|| "presets must be a list of preset names".to_string())?;
    let mut out: Vec<String> = vec![];
    for n in names {
        let n = n
            .as_str()
            .map(str::trim)
            .ok_or_else(|| format!("presets must hold only names, not {n}"))?;
        let bare = n
            .strip_prefix(crate::delivery::engine::tier_presets::CUSTOM_PREFIX)
            .or_else(|| n.strip_prefix("local."))
            .unwrap_or(n);
        if !preset_name_ok(bare) {
            return Err(format!(
                "presets has {n:?}, which is not a preset name (lowercase letters, digits, - \
                 and _, optionally prefixed by custom: or local.)"
            ));
        }
        if !out.iter().any(|o| o == n) {
            out.push(n.to_string());
        }
    }
    if out.len() > MAX_TIER_PRESETS {
        return Err(format!(
            "presets may name at most {MAX_TIER_PRESETS} presets (got {})",
            out.len()
        ));
    }
    Ok(out)
}

/// `delivery.auto_merge_presets`: each preset's globs checked as `delivery.auto_merge_tiers`
/// checks them.
fn risk_presets(v: &Value) -> Result<Value, String> {
    let o = v
        .as_object()
        .ok_or_else(|| "must be an object of preset names to presets".to_string())?;
    if o.len() > MAX_CUSTOM_PRESETS {
        return Err(format!("may hold at most {MAX_CUSTOM_PRESETS} presets"));
    }
    let mut out = Map::new();
    for (name, p) in o {
        if !preset_name_ok(name) {
            return Err(format!(
                "has {name:?}, which is not a preset name (lowercase letters, digits, - and _)"
            ));
        }
        let f = object(p, &["description", "high", "low", "default"])
            .map_err(|why| format!("preset {name} {why}"))?;
        let description = f["description"]
            .as_str()
            .map(str::trim)
            .filter(|d| {
                d.chars().count() <= MAX_PRESET_DESCRIPTION && !d.chars().any(char::is_control)
            })
            .ok_or_else(|| {
                format!(
                    "preset {name} description must be one line of at most \
                     {MAX_PRESET_DESCRIPTION} characters"
                )
            })?;
        let mut tiers = risk_tiers(&json!({
            "high": f["high"], "low": f["low"], "default": f["default"]
        }))
        .map_err(|why| format!("preset {name}: {why}"))?;
        tiers["description"] = json!(description);
        out.insert(name.clone(), tiers);
    }
    Ok(Value::Object(out))
}

/// `work.schedules`: each schedule's `title` and `when` are required; `body`, `if_open`,
/// `start_now` and `priority` take their defaults.
fn schedules(v: &Value) -> Result<Value, String> {
    const FIELDS: &[&str] = &[
        "title",
        "body",
        "when",
        "if_open",
        "start_now",
        "priority",
        "job",
    ];
    let o = v
        .as_object()
        .ok_or_else(|| "must be an object of schedule names to schedules".to_string())?;
    if o.len() > MAX_SCHEDULES {
        return Err(format!("may hold at most {MAX_SCHEDULES} schedules"));
    }
    let mut out = Map::new();
    for (name, s) in o {
        if !preset_name_ok(name) {
            return Err(format!(
                "has {name:?}, which is not a schedule name (lowercase letters, digits, - and _)"
            ));
        }
        let f = s.as_object().ok_or_else(|| {
            format!(
                "schedule {name} must be an object with {}",
                FIELDS.join(", ")
            )
        })?;
        if let Some(extra) = f.keys().find(|k| !FIELDS.contains(&k.as_str())) {
            return Err(format!("schedule {name} has an unknown field {extra:?}"));
        }
        let title = f
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| {
                !t.is_empty()
                    && t.chars().count() <= MAX_SCHEDULE_TITLE
                    && !t.chars().any(char::is_control)
            })
            .ok_or_else(|| {
                format!(
                    "schedule {name} title must be one line of 1 to {MAX_SCHEDULE_TITLE} \
                     characters"
                )
            })?;
        let body = match f.get("body") {
            None => json!(""),
            Some(b) if b.as_str().is_some_and(|b| b.trim().is_empty()) => json!(""),
            Some(b) => {
                text(b, MAX_SCHEDULE_BODY).map_err(|why| format!("schedule {name} body {why}"))?
            }
        };
        let when = f
            .get("when")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("schedule {name} when must be a preset or a cron expression"))?;
        crate::schedule::When::parse(when).map_err(|why| format!("schedule {name} when: {why}"))?;
        let if_open = match f.get("if_open") {
            None => json!("skip"),
            Some(_) => field(f, "if_open", SCHEDULE_IF_OPEN)
                .map_err(|why| format!("schedule {name} {why}"))?,
        };
        let start_now = match f.get("start_now") {
            None => false,
            Some(b) => b
                .as_bool()
                .ok_or_else(|| format!("schedule {name} start_now must be true or false"))?,
        };
        let priority = match f.get("priority") {
            None => json!("normal"),
            Some(_) => {
                let all = crate::domain::Priority::ALL.map(|p| p.as_str());
                field(f, "priority", &all).map_err(|why| format!("schedule {name} {why}"))?
            }
        };
        // `job`: a standing job's name; absent, null or blank is none (and is left out).
        let job = match f.get("job") {
            None | Some(Value::Null) => None,
            Some(j) => match j.as_str().map(str::trim) {
                Some("") => None,
                Some(j)
                    if j.chars().count() <= MAX_SCHEDULE_TITLE
                        && !j.chars().any(char::is_control) =>
                {
                    Some(j)
                }
                _ => return Err(format!("schedule {name} job must be a standing job's name")),
            },
        };
        let mut schedule = json!({
            "title": title,
            "body": body,
            "when": when.split_whitespace().collect::<Vec<_>>().join(" "),
            "if_open": if_open,
            "start_now": start_now,
            "priority": priority,
        });
        if let Some(job) = job {
            schedule["job"] = json!(job);
        }
        out.insert(name.clone(), schedule);
    }
    Ok(Value::Object(out))
}

/// A JSON pointer: empty (the whole event) or `/`-led, one line, at most
/// `MAX_TRIGGER_POINTER` characters.
fn trigger_pointer(rule: &str, what: &str, p: &Value) -> Result<String, String> {
    match p.as_str() {
        Some(p)
            if (p.is_empty() || p.starts_with('/'))
                && p.chars().count() <= MAX_TRIGGER_POINTER
                && !p.chars().any(char::is_control) =>
        {
            Ok(p.to_string())
        }
        _ => Err(format!(
            "trigger {rule} {what} must be a JSON pointer like /issue/id"
        )),
    }
}

/// `work.triggers`: each rule's `on` is required, and `title` for an `on: webhook` rule;
/// `key`, `where`, `contains` and `pick` only belong to webhook rules. `min_severity` only
/// belongs to security alert rules. `priority` is never urgent.
fn triggers(v: &Value) -> Result<Value, String> {
    const COMMON: &[&str] = &["on", "title", "body", "priority", "job", "min_severity"];
    const WEBHOOK: &[&str] = &["key", "where", "contains", "pick"];
    let o = v
        .as_object()
        .ok_or_else(|| "must be an object of trigger names to rules".to_string())?;
    if o.len() > MAX_TRIGGERS {
        return Err(format!("may hold at most {MAX_TRIGGERS} triggers"));
    }
    let mut out = Map::new();
    for (name, r) in o {
        if !preset_name_ok(name) {
            return Err(format!(
                "has {name:?}, which is not a trigger name (lowercase letters, digits, - and _)"
            ));
        }
        let f = r
            .as_object()
            .ok_or_else(|| format!("trigger {name} must be an object with on and title"))?;
        let on = f
            .get("on")
            .and_then(Value::as_str)
            .filter(|on| crate::trigger::ON.contains(on))
            .ok_or_else(|| {
                format!(
                    "trigger {name} on must be one of {}",
                    crate::trigger::ON.join(", ")
                )
            })?;
        let webhook = on == "webhook";
        let security_alert = on == "security_alert";
        if let Some(extra) = f.keys().find(|k| {
            (!COMMON.contains(&k.as_str()) && !(webhook && WEBHOOK.contains(&k.as_str())))
                || (k.as_str() == "min_severity" && !security_alert)
        }) {
            return Err(format!(
                "trigger {name} has an unknown field {extra:?} for on: {on}"
            ));
        }
        let mut rule = Map::new();
        rule.insert("on".into(), json!(on));
        match f.get("title").map(|t| t.as_str().map(str::trim)) {
            None if !webhook => {}
            Some(Some(t))
                if !t.is_empty()
                    && t.chars().count() <= MAX_SCHEDULE_TITLE
                    && !t.chars().any(char::is_control) =>
            {
                rule.insert("title".into(), json!(t));
            }
            _ => {
                return Err(format!(
                    "trigger {name} title must be one line of 1 to {MAX_SCHEDULE_TITLE} \
                     characters"
                ));
            }
        }
        let body = match f.get("body") {
            None => json!(""),
            Some(b) if b.as_str().is_some_and(|b| b.trim().is_empty()) => json!(""),
            Some(b) => {
                text(b, MAX_SCHEDULE_BODY).map_err(|why| format!("trigger {name} body {why}"))?
            }
        };
        rule.insert("body".into(), body);
        let priority = match f.get("priority") {
            None => json!("normal"),
            Some(_) => field(f, "priority", &["low", "normal", "high"])
                .map_err(|why| format!("trigger {name} {why}"))?,
        };
        rule.insert("priority".into(), priority);
        if security_alert {
            let severity = match f.get("min_severity") {
                None => json!("low"),
                Some(_) => field(f, "min_severity", &["low", "medium", "high", "critical"])
                    .map_err(|why| format!("trigger {name} {why}"))?,
            };
            rule.insert("min_severity".into(), severity);
        }
        match f.get("job") {
            None | Some(Value::Null) => {}
            Some(j) => match j.as_str().map(str::trim) {
                Some("") => {}
                Some(j)
                    if j.chars().count() <= MAX_SCHEDULE_TITLE
                        && !j.chars().any(char::is_control) =>
                {
                    rule.insert("job".into(), json!(j));
                }
                _ => return Err(format!("trigger {name} job must be a standing job's name")),
            },
        }
        if webhook {
            if let Some(k) = f.get("key").filter(|k| !k.is_null()) {
                rule.insert("key".into(), json!(trigger_pointer(name, "key", k)?));
            }
            let map_of = |what: &str| -> Result<Map<String, Value>, String> {
                match f.get(what) {
                    None | Some(Value::Null) => Ok(Map::new()),
                    Some(Value::Object(m)) if m.len() <= MAX_TRIGGER_MATCHES => Ok(m.clone()),
                    Some(_) => Err(format!(
                        "trigger {name} {what} must be an object of at most \
                         {MAX_TRIGGER_MATCHES} JSON pointers"
                    )),
                }
            };
            let mut r#where = Map::new();
            for (p, want) in map_of("where")? {
                trigger_pointer(name, "where", &json!(p))?;
                if want.to_string().chars().count() > MAX_TRIGGER_POINTER {
                    return Err(format!(
                        "trigger {name} where {p} must be at most {MAX_TRIGGER_POINTER} \
                         characters of JSON"
                    ));
                }
                r#where.insert(p, want);
            }
            rule.insert("where".into(), Value::Object(r#where));
            let mut contains = Map::new();
            for (p, part) in map_of("contains")? {
                trigger_pointer(name, "contains", &json!(p))?;
                match part.as_str() {
                    Some(s)
                        if !s.is_empty()
                            && s.chars().count() <= MAX_TRIGGER_POINTER
                            && !s.chars().any(char::is_control) =>
                    {
                        contains.insert(p, json!(s));
                    }
                    _ => {
                        return Err(format!(
                            "trigger {name} contains {p} must be one line of 1 to \
                             {MAX_TRIGGER_POINTER} characters"
                        ));
                    }
                }
            }
            rule.insert("contains".into(), Value::Object(contains));
            let pick = match f.get("pick") {
                None | Some(Value::Null) => vec![],
                Some(Value::Array(a)) if a.len() <= MAX_TRIGGER_MATCHES => a
                    .iter()
                    .map(|p| trigger_pointer(name, "pick", p))
                    .collect::<Result<Vec<_>, _>>()?,
                Some(_) => {
                    return Err(format!(
                        "trigger {name} pick must be a list of at most {MAX_TRIGGER_MATCHES} \
                         JSON pointers"
                    ));
                }
            };
            rule.insert("pick".into(), json!(pick));
        }
        out.insert(name.clone(), Value::Object(rule));
    }
    Ok(Value::Object(out))
}

/// A label mode and optional names keyed by the built-in label id.
/// The most extra checklist items, and the longest item text in characters.
pub const MAX_CHECKLIST_ITEMS: usize = 20;
const MAX_CHECKLIST_TEXT: usize = 120;

fn checklist_items(v: &Value) -> Result<Value, String> {
    let items = v
        .as_array()
        .ok_or_else(|| "must be a list of {id, text, reset_on_push, check} items".to_string())?;
    if items.len() > MAX_CHECKLIST_ITEMS {
        return Err(format!("may hold at most {MAX_CHECKLIST_ITEMS} items"));
    }
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in items {
        let o = item
            .as_object()
            .ok_or_else(|| "each item must be an object with id and text".to_string())?;
        if let Some(extra) = o
            .keys()
            .find(|k| !["id", "text", "reset_on_push", "check"].contains(&k.as_str()))
        {
            return Err(format!("an item has an unknown field {extra:?}"));
        }
        let id = o
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| {
                !id.is_empty()
                    && id.len() <= 60
                    && id
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            })
            .ok_or_else(|| {
                "an item id must be lowercase letters, digits and -, at most 60".to_string()
            })?;
        if !seen.insert(id) {
            return Err(format!("item id {id:?} appears twice"));
        }
        let check = match o.get("check") {
            None => None,
            Some(c) => Some(
                c.as_str()
                    .filter(|c| {
                        c.strip_prefix("extension:").is_some_and(|name| {
                            (1..=64).contains(&name.len())
                                && name.chars().all(|c| {
                                    c.is_ascii_lowercase()
                                        || c.is_ascii_digit()
                                        || matches!(c, '.' | '_' | '-')
                                })
                        })
                    })
                    .ok_or_else(|| {
                        format!(
                            "item {id}: check must be \"extension:<name>\", a name of at most \
                             64 lowercase letters, digits, ., _ and -"
                        )
                    })?,
            ),
        };
        let text = o
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| {
                !t.is_empty()
                    && t.chars().count() <= MAX_CHECKLIST_TEXT
                    && !t.chars().any(char::is_control)
            })
            .ok_or_else(|| {
                format!(
                    "item {id}: text must be one line of at most {MAX_CHECKLIST_TEXT} characters"
                )
            })?;
        let reset = match o.get("reset_on_push") {
            None => false,
            Some(b) => b
                .as_bool()
                .ok_or_else(|| format!("item {id}: reset_on_push must be true or false"))?,
        };
        if check.is_some() && reset {
            return Err(format!(
                "item {id}: an item an extension ticks cannot also reset_on_push; its tick is \
                 already for one head"
            ));
        }
        let mut item = json!({"id": id, "text": text, "reset_on_push": reset});
        if let Some(check) = check {
            item["check"] = json!(check);
        }
        out.push(item);
    }
    Ok(Value::Array(out))
}

fn label_policy(v: &Value) -> Result<Value, String> {
    let o = object(v, &["mode", "names"])?;
    let mode = field(o, "mode", &["shadow", "live"])?;
    let names = o["names"]
        .as_object()
        .ok_or_else(|| "names must be an object of label ids to names".to_string())?;
    if names.len() > PR_LABEL_KEYS.len() {
        return Err(format!(
            "names may set at most {} labels",
            PR_LABEL_KEYS.len()
        ));
    }
    let mut out = Map::new();
    for (id, name) in names {
        if !PR_LABEL_KEYS.contains(&id.as_str()) {
            return Err(format!("unknown label id {id:?}"));
        }
        let name = name
            .as_str()
            .map(str::trim)
            .filter(|name| {
                !name.is_empty() && name.len() <= 50 && !name.chars().any(char::is_control)
            })
            .ok_or_else(|| {
                format!("{id} must be a non-empty label name of at most 50 characters")
            })?;
        out.insert(id.clone(), json!(name));
    }
    let names = Value::Object(out);
    let mut unique = std::collections::BTreeSet::new();
    for name in names
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(_, v)| v.as_str())
    {
        if !unique.insert(name.to_ascii_lowercase()) {
            return Err("label names must be unique (ignoring case)".to_string());
        }
    }
    Ok(json!({"mode": mode, "names": names}))
}

/// `delivery.auto_merge_tiers` from the Settings list editor: `high` and `low` hold one glob
/// per line. Lines are trimmed, blank lines and duplicates (after normalising) dropped, and
/// each glob is checked as the setting checks it. An error names the list and the line,
/// counted from 1 with blank lines included, as the field shows them:
/// `High-risk line 7: invalid glob "src/[": …`. The value it returns is what the setting
/// stores (`check` normalises it again, to the same thing).
pub fn risk_tiers_from_lines(
    presets: &str,
    high: &str,
    low: &str,
    default: &str,
) -> Result<Value, String> {
    let mut out = Map::new();
    // Presets: names separated by commas or spaces.
    let names: Vec<&str> = presets
        .split([',', ' ', '\n', '\r', '\t'])
        .filter(|n| !n.is_empty())
        .collect();
    if !names.is_empty() {
        out.insert("presets".to_string(), json!(preset_names(&json!(names))?));
    }
    for (name, label, text) in [("high", "High-risk", high), ("low", "Low-risk", low)] {
        out.insert(name.to_string(), json!(glob_lines(label, text)?));
    }
    let default = default.trim();
    if !RISK_TIERS.contains(&default) {
        return Err("the default for unmatched paths must be low or high".into());
    }
    out.insert("default".to_string(), json!(default));
    Ok(Value::Object(out))
}

/// One list of globs from the Settings list editor, one per line: trimmed, blank lines and
/// duplicates (after normalising) dropped. An error names `label` and the line, counted
/// from 1 with blank lines included.
fn glob_lines(label: &str, text: &str) -> Result<Vec<String>, String> {
    let mut globs: Vec<String> = Vec::new();
    for (at, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let glob = crate::store::normalize_glob(line)
            .map_err(|why| format!("{label} line {}: invalid glob {line:?}: {why}", at + 1))?;
        if !globs.contains(&glob) {
            globs.push(glob);
        }
    }
    if globs.len() > MAX_TIER_GLOBS {
        return Err(format!(
            "{label} paths may hold at most {MAX_TIER_GLOBS} globs (got {})",
            globs.len()
        ));
    }
    Ok(globs)
}

/// One preset's group of fields in the Settings editor for `delivery.auto_merge_presets`.
pub struct PresetFields<'a> {
    pub name: &'a str,
    pub description: &'a str,
    pub default: &'a str,
    pub high: &'a str,
    pub low: &'a str,
}

/// `delivery.auto_merge_presets` from the Settings editor: one group of fields per preset. A
/// group with a blank name is left out (the empty group, or a preset being removed). Names
/// are checked as the setting checks them, and globs as risk tiers' lines are, an error
/// naming the preset and the line (`Preset mine high-risk line 2: invalid glob …`).
pub fn risk_presets_from_fields(groups: &[PresetFields<'_>]) -> Result<Value, String> {
    let mut out = Map::new();
    for g in groups {
        let name = g.name.trim();
        if name.is_empty() {
            continue;
        }
        if !preset_name_ok(name) {
            return Err(format!(
                "{name:?} is not a preset name (lowercase letters, digits, - and _, at most \
                 {MAX_PRESET_NAME})"
            ));
        }
        if out.contains_key(name) {
            return Err(format!("two presets are named {name}"));
        }
        let default = g.default.trim();
        if !RISK_TIERS.contains(&default) {
            return Err(format!(
                "preset {name}: the default for unmatched paths must be low or high"
            ));
        }
        out.insert(
            name.to_string(),
            json!({
                "description": g.description.trim(),
                "high": glob_lines(&format!("Preset {name} high-risk"), g.high)?,
                "low": glob_lines(&format!("Preset {name} low-risk"), g.low)?,
                "default": default,
            }),
        );
    }
    if out.len() > MAX_CUSTOM_PRESETS {
        return Err(format!("at most {MAX_CUSTOM_PRESETS} presets"));
    }
    Ok(Value::Object(out))
}

/// The longest model name `work.planning_model` takes.
const MAX_MODEL_NAME: usize = 100;

/// Claude Code's model lines, most capable first. Neither Claude Code nor Codex says which
/// model is the most capable, and Claude Code's `default` is the everyday model (Opus), not
/// the top one, so the order is fixed here.
const CLAUDE_LINES: &[&str] = &["mythos", "fable", "opus", "sonnet", "haiku"];

/// The model `best` plans on for `harness`, given the models its machine reported
/// (`reported`, possibly none). Claude Code: the reported alias of the highest line in
/// `CLAUDE_LINES`, else `fable` (the Agent tool maps an alias to the newest model of its
/// line). Codex: the model its app-server marks default. Others, or nothing reported for
/// Codex: `None`, the agent's most capable model.
pub fn best_planning_model(
    harness: &str,
    reported: &[crate::store::ReportedModel],
) -> Option<String> {
    match harness {
        "claude-code" => Some(
            CLAUDE_LINES
                .iter()
                .find(|line| reported.iter().any(|m| m.id == **line))
                .unwrap_or(&"fable")
                .to_string(),
        ),
        "codex" => reported.iter().find(|m| m.is_default).map(|m| m.id.clone()),
        _ => None,
    }
}

fn known_harness(name: &str) -> bool {
    crate::install::Harness::ALL
        .iter()
        .any(|h| h.name() == name)
}

/// `work.planning_model`: known harness names to a model name (or `best`).
fn planning_models(v: &Value) -> Result<Value, String> {
    let o = v
        .as_object()
        .ok_or_else(|| "must be an object of harness names to models".to_string())?;
    let mut out = Map::new();
    for (harness, model) in o {
        if !known_harness(harness) {
            return Err(format!("unknown harness {harness:?}"));
        }
        let model = model.as_str().map(str::trim).unwrap_or_default();
        if model.is_empty()
            || model.chars().count() > MAX_MODEL_NAME
            || model
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || c == '`')
        {
            return Err(format!(
                "{harness}: the model must be one word of at most {MAX_MODEL_NAME} characters"
            ));
        }
        out.insert(harness.clone(), json!(model));
    }
    Ok(Value::Object(out))
}

/// `work.planning_model` from the Settings editor: one `harness = model` per line. An unknown
/// harness, a line without `=`, an empty model or a harness given twice is an error naming
/// the line, counted from 1 with blank lines included.
pub fn planning_models_from_lines(text: &str) -> Result<Value, String> {
    let mut out = Map::new();
    for (at, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let at = at + 1;
        let Some((harness, model)) = line.split_once('=').map(|(k, m)| (k.trim(), m.trim())) else {
            return Err(format!("Planning models line {at}: write harness = model"));
        };
        if !known_harness(harness) {
            return Err(format!(
                "Planning models line {at}: unknown harness {harness:?}"
            ));
        }
        if model.is_empty() {
            return Err(format!("Planning models line {at}: {harness} has no model"));
        }
        if out.contains_key(harness) {
            return Err(format!(
                "Planning models line {at}: {harness} is given twice"
            ));
        }
        out.insert(harness.to_string(), json!(model));
    }
    planning_models(&Value::Object(out))
}

/// `delivery.pr_labels` from the Settings editor: the mode, and one `key = Name` per line.
/// A key not listed keeps its default name. An unknown key, a line without `=`, an empty
/// name or a key given twice is an error naming the line, counted from 1 with blank lines
/// included.
pub fn label_policy_from_lines(mode: &str, names: &str) -> Result<Value, String> {
    let mode = mode.trim();
    if !["shadow", "live"].contains(&mode) {
        return Err("the mode must be shadow or live".into());
    }
    let mut out = Map::new();
    for (at, line) in names.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let at = at + 1;
        let Some((key, name)) = line.split_once('=').map(|(k, n)| (k.trim(), n.trim())) else {
            return Err(format!("Label names line {at}: write key = Name"));
        };
        if !PR_LABEL_KEYS.contains(&key) {
            return Err(format!("Label names line {at}: unknown label key {key:?}"));
        }
        if name.is_empty() {
            return Err(format!("Label names line {at}: {key} has no name"));
        }
        if out.contains_key(key) {
            return Err(format!("Label names line {at}: {key} is named twice"));
        }
        out.insert(key.to_string(), json!(name));
    }
    Ok(json!({"mode": mode, "names": out}))
}

/// `fleet.labels` from the Settings editor: one label per line. A line that is not one
/// word is an error naming the line, counted from 1 with blank lines included; blanks and
/// repeats are dropped.
pub fn labels_from_lines(text: &str) -> Result<Value, String> {
    let mut out: Vec<&str> = Vec::new();
    for (at, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        fleet_word(line).map_err(|why| format!("Fleet labels line {}: {why}", at + 1))?;
        out.push(line);
    }
    labels(&json!(out))
}

fn stages(v: &Value) -> Result<Value, String> {
    let mut out = Vec::new();
    for s in v.as_array().ok_or("must be a list of stages")? {
        let stage = s
            .as_str()
            .and_then(|s| s.parse::<DeliveryStage>().ok())
            .ok_or_else(|| format!("unknown stage {s}: use in_pr, merged, released or deployed"))?;
        out.push(stage);
    }
    out.sort();
    out.dedup();
    Ok(json!(out.iter().map(|s| s.as_str()).collect::<Vec<_>>()))
}

fn tag_pattern(v: &Value) -> Result<Value, String> {
    let s = v.as_str().ok_or("must be text")?.trim();
    if !s.is_empty() {
        crate::shared::signal::check_tag_pattern(s)?;
    }
    Ok(json!(s))
}

fn environment(v: &Value) -> Result<Value, String> {
    let s = v.as_str().ok_or("must be text")?.trim();
    crate::shared::signal::check_environment(s)?;
    Ok(json!(s))
}

fn text(v: &Value, max: usize) -> Result<Value, String> {
    let s = v.as_str().map(str::trim).unwrap_or_default();
    if s.is_empty() {
        return Err("must not be empty".to_string());
    }
    if s.chars().count() > max {
        return Err(format!("must be at most {max} characters"));
    }
    if s.chars().any(|c| c.is_control() && c != '\n' && c != '\t') {
        return Err("must not hold control characters".to_string());
    }
    Ok(json!(s))
}

/// Like `text`, but blank is allowed (no instructions, the default) and the cap is in bytes.
fn instructions(v: &Value) -> Result<Value, String> {
    use crate::service::context::MAX_LAYER;
    if v.as_str().is_some_and(|s| s.trim().is_empty()) {
        return Ok(json!(""));
    }
    let ok = text(v, MAX_LAYER)?;
    if ok.as_str().map_or(0, str::len) > MAX_LAYER {
        return Err(format!("must be at most {MAX_LAYER} bytes"));
    }
    Ok(ok)
}

/// The longest GitHub login.
const MAX_LOGIN: usize = 39;

fn login(v: &Value) -> Result<Value, String> {
    let s = v.as_str().map(str::trim).unwrap_or_default();
    let name = s.strip_suffix("[bot]").unwrap_or(s);
    let ok = !name.is_empty()
        && name.len() <= MAX_LOGIN
        && !name.starts_with('-')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if ok {
        Ok(json!(s))
    } else {
        Err("must be a GitHub login: letters, digits and -, optionally ending in [bot]".into())
    }
}

/// One fleet word (a node name or a label): at most 100 characters, no spaces or commas.
fn fleet_word(s: &str) -> Result<(), String> {
    if s.chars().count() > 100 {
        return Err("must be at most 100 characters".into());
    }
    if s.chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == ',')
    {
        return Err(format!("{s:?} must be one word, without spaces or commas"));
    }
    Ok(())
}

fn node_name(v: &Value) -> Result<Value, String> {
    let s = v
        .as_str()
        .ok_or_else(|| "must be a node name".to_string())?
        .trim();
    fleet_word(s)?;
    Ok(json!(s))
}

fn labels(v: &Value) -> Result<Value, String> {
    let list = v
        .as_array()
        .ok_or_else(|| "must be a list of labels".to_string())?;
    let mut out: Vec<String> = Vec::new();
    for item in list {
        let s = item
            .as_str()
            .ok_or_else(|| "each label must be text".to_string())?
            .trim();
        if s.is_empty() {
            return Err("a label must not be empty".into());
        }
        fleet_word(s)?;
        if !out.iter().any(|o| o == s) {
            out.push(s.to_string());
        }
    }
    if out.len() > 32 {
        return Err("must hold at most 32 labels".into());
    }
    Ok(json!(out))
}

/// `work.plan_low`: globs normalised as task paths are, duplicates dropped, order kept.
fn globs(v: &Value) -> Result<Value, String> {
    let list = v
        .as_array()
        .ok_or_else(|| "must be a list of globs".to_string())?;
    if list.len() > MAX_TIER_GLOBS {
        return Err(format!(
            "may hold at most {MAX_TIER_GLOBS} globs (got {})",
            list.len()
        ));
    }
    let mut out: Vec<String> = Vec::with_capacity(list.len());
    for g in list {
        let g = g
            .as_str()
            .ok_or_else(|| format!("must hold only glob strings, not {g}"))?;
        let normal = crate::store::normalize_paths(&[g.to_string()])
            .map_err(|e| format!("has a bad glob: {e}"))?
            .remove(0);
        if !out.contains(&normal) {
            out.push(normal);
        }
    }
    Ok(json!(out))
}

/// A `Kind::Globs` value from a textarea: one glob per line, blank lines skipped.
pub fn globs_from_lines(text: &str) -> Result<Value, String> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    globs(&json!(lines))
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
    /// The workspace repo's value, when its `axle.toml` sets it.
    pub workspace: Option<Value>,
    /// The project repo's value, when its `.axle/config.toml` sets it.
    pub repo: Option<Value>,
    /// `axle.toml` locks it: the value is the workspace's (or the built-in default) whatever
    /// the other layers say, and a UI write is refused.
    pub locked: bool,
    /// The commit of the file layer the value came from.
    pub commit: Option<String>,
}

impl EffectiveSetting {
    /// `source`, with the commit for a file layer: `workspace_repo@abc1234`.
    pub fn source_label(&self) -> String {
        match &self.commit {
            Some(c) => format!("{}@{}", self.source.as_str(), &c[..c.len().min(7)]),
            None => self.source.as_str().to_string(),
        }
    }
}

/// One config file's applied values: what a stored snapshot holds.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FileLayer {
    pub commit: String,
    /// Registered key → value. Values are checked again on read, like stored rows.
    pub settings: Map<String, Value>,
    /// The keys `axle.toml` locks (always empty for a repo file).
    pub lock: Vec<String>,
    pub local_presets: Value,
}

impl FileLayer {
    /// Decode the settings and locks of an applied config snapshot.
    pub fn from_parsed(commit: String, parsed: Option<&Value>) -> Self {
        FileLayer {
            commit,
            settings: parsed
                .and_then(|p| p.get("settings"))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
            lock: parsed
                .and_then(|p| p.get("lock"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|k| k.as_str().map(str::to_string))
                .collect(),
            local_presets: parsed
                .and_then(|p| p.get("local_presets"))
                .cloned()
                .unwrap_or_else(|| json!({})),
        }
    }
}

/// The two file layers around the stored rows (see [`Effective::resolve_layers`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FileLayers {
    pub workspace: Option<FileLayer>,
    pub repo: Option<FileLayer>,
}

impl FileLayers {
    /// Whether the workspace repo locks `key`.
    pub fn locks(&self, key: &str) -> bool {
        self.workspace
            .as_ref()
            .is_some_and(|w| w.lock.iter().any(|k| k == key))
    }
}

/// Every registered key resolved for the owner, or for one project.
#[derive(Debug, Clone)]
pub struct Effective {
    pub entries: Vec<EffectiveSetting>,
    local_presets: Value,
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
    pub reminder_minutes: u32,
    pub busy_minutes: u32,
    pub limit_percent: u32,
    /// Whole US dollars a day for API-key sessions.
    pub daily_budget_usd: u32,
}

/// The owner-controlled automatic plan approval timing for one project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanAutoPolicy {
    /// `off`, `immediate`, `5m`, `15m` or `1h`.
    pub mode: &'static str,
}

impl PlanAutoPolicy {
    /// The veto delay in seconds, or `None` when automatic approval is off.
    pub fn delay_seconds(self) -> Option<u64> {
        match self.mode {
            "immediate" => Some(0),
            "5m" => Some(5 * 60),
            "15m" => Some(15 * 60),
            "1h" => Some(60 * 60),
            _ => None,
        }
    }
}

impl Effective {
    /// Resolves the owner's rows and, for a project, its rows. Rows with unknown keys or
    /// values the registry no longer accepts are ignored, and so is a project row for a key
    /// that is set in the owner's defaults only.
    pub fn resolve(user: &[StoredSetting], project: Option<&[StoredSetting]>) -> Self {
        Self::resolve_with_defaults(user, project, &FileLayers::default(), &[])
    }

    /// [`resolve`](Self::resolve) with the config file layers, lowest to highest: default,
    /// workspace repo, owner, project repo, project. A key the workspace locks takes the
    /// workspace's value, or the built-in default when it sets none. A repo value for a key
    /// that is not per project is ignored, as a project row is.
    pub fn resolve_layers(
        user: &[StoredSetting],
        project: Option<&[StoredSetting]>,
        files: &FileLayers,
    ) -> Self {
        Self::resolve_with_defaults(user, project, files, &[])
    }

    fn resolve_with_defaults(
        user: &[StoredSetting],
        project: Option<&[StoredSetting]>,
        files: &FileLayers,
        defaults: &[(&str, Value)],
    ) -> Self {
        let file = |layer: Option<&FileLayer>, spec: &KeySpec| {
            let layer = layer.filter(|_| spec.from_file)?;
            let v = spec.validate(layer.settings.get(spec.key)?).ok()?;
            Some((v, layer.commit.clone()))
        };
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
                let workspace = file(files.workspace.as_ref(), spec);
                let repo = file(files.repo.as_ref().filter(|_| spec.per_project), spec);
                let locked = spec.from_file && files.locks(spec.key);
                let picked = if locked {
                    workspace
                        .clone()
                        .map(|(v, c)| (v, Source::WorkspaceRepo, Some(c)))
                } else {
                    project
                        .clone()
                        .map(|v| (v, Source::Project, None))
                        .or_else(|| repo.clone().map(|(v, c)| (v, Source::RepoFile, Some(c))))
                        .or_else(|| user.clone().map(|v| (v, Source::User, None)))
                        .or_else(|| {
                            workspace
                                .clone()
                                .map(|(v, c)| (v, Source::WorkspaceRepo, Some(c)))
                        })
                };
                let (value, source, commit) = picked.unwrap_or_else(|| {
                    (
                        defaults
                            .iter()
                            .find(|(key, _)| *key == spec.key)
                            .map(|(_, value)| value.clone())
                            .unwrap_or_else(|| spec.default_value()),
                        Source::Default,
                        None,
                    )
                });
                EffectiveSetting {
                    spec,
                    value,
                    source,
                    user,
                    project,
                    workspace: workspace.map(|(v, _)| v),
                    repo: repo.map(|(v, _)| v),
                    locked,
                    commit,
                }
            })
            .collect();
        let mut local_presets = files
            .workspace
            .as_ref()
            .map(|w| w.local_presets.clone())
            .unwrap_or_else(|| json!({}));
        if let (Some(base), Some(repo)) = (local_presets.as_object_mut(), files.repo.as_ref())
            && let Some(overrides) = repo.local_presets.as_object()
        {
            base.extend(overrides.clone());
        }
        Self {
            entries,
            local_presets,
        }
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

    /// `work.claim_over_limit` is `refuse`.
    pub fn claim_over_limit_refuses(&self) -> bool {
        self.value("work.claim_over_limit").as_str() == Some("refuse")
    }

    /// `work.require_plan_default`.
    pub fn require_plan_default(&self) -> bool {
        self.value("work.require_plan_default")
            .as_bool()
            .unwrap_or(false)
    }

    /// `work.task_nesting_limit` for agent-created task trees.
    pub fn task_nesting_limit(&self) -> u32 {
        self.value("work.task_nesting_limit")
            .as_u64()
            .map_or(4, |n| n.clamp(1, 16) as u32)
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

    /// `work.schedules`, by name. A stored schedule that no longer parses is left out.
    pub fn schedules(&self) -> Vec<crate::schedule::Schedule> {
        let v = self.value("work.schedules");
        let Some(o) = v.as_object() else {
            return vec![];
        };
        o.iter()
            .filter_map(|(name, s)| {
                let str_at = |f: &str| s.get(f).and_then(Value::as_str).unwrap_or_default();
                Some(crate::schedule::Schedule {
                    name: name.clone(),
                    title: str_at("title").to_string(),
                    body: str_at("body").to_string(),
                    when: crate::schedule::When::parse(str_at("when")).ok()?,
                    stack: str_at("if_open") == "stack",
                    start_now: s.get("start_now").and_then(Value::as_bool).unwrap_or(false),
                    priority: str_at("priority").parse().unwrap_or_default(),
                    job: s.get("job").and_then(Value::as_str).map(str::to_string),
                })
            })
            .collect()
    }

    /// `work.triggers`, in name order. A stored rule that no longer parses is left out.
    pub fn triggers(&self) -> Vec<crate::trigger::Rule> {
        let v = self.value("work.triggers");
        let Some(o) = v.as_object() else {
            return vec![];
        };
        let mut rules: Vec<_> = o
            .iter()
            .filter_map(|(name, r)| {
                let str_at = |f: &str| r.get(f).and_then(Value::as_str);
                let pairs = |f: &str| {
                    r.get(f)
                        .and_then(Value::as_object)
                        .map(|m| m.iter().map(|(p, v)| (p.clone(), v.clone())).collect())
                        .unwrap_or_default()
                };
                Some(crate::trigger::Rule {
                    name: name.clone(),
                    on: str_at("on")?.to_string(),
                    title: str_at("title").unwrap_or_default().to_string(),
                    body: str_at("body").unwrap_or_default().to_string(),
                    key: str_at("key").map(str::to_string),
                    r#where: pairs("where"),
                    contains: pairs("contains")
                        .into_iter()
                        .filter_map(|(p, v): (String, Value)| Some((p, v.as_str()?.to_string())))
                        .collect(),
                    pick: r
                        .get("pick")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(|p| p.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default(),
                    priority: str_at("priority")
                        .and_then(|p| p.parse().ok())
                        .filter(|p| *p != crate::domain::Priority::Urgent)
                        .unwrap_or_default(),
                    job: str_at("job").map(str::to_string),
                    min_severity: str_at("min_severity").map(str::to_string),
                })
            })
            .collect();
        rules.sort_by(|a, b| a.name.cmp(&b.name));
        rules
    }

    /// `done.auto_ack_days`: `None` when it is 0 (never auto-ack).
    pub fn auto_ack_days(&self) -> Option<u32> {
        let days = self
            .value("done.auto_ack_days")
            .as_u64()
            .map_or(DEFAULT_AUTO_ACK_DAYS, |n| n as u32);
        (days > 0).then_some(days)
    }

    /// The five Release and deploy keys over `base` (the project's stored row, or
    /// `ProjectDelivery::defaults`): what `project_delivery` should hold for it. `auto`, and a
    /// GitHub source on a key that is not on `github.com`, resolve to GitHub for a
    /// `github.com` key and generic otherwise, as the defaults do.
    pub fn delivery(&self, project_key: &str, mut base: ProjectDelivery) -> ProjectDelivery {
        let defaults = ProjectDelivery::defaults_for(base.project_id, project_key, base.updated_at);
        let github = crate::shared::links::is_github_key(project_key);
        let text = |key: &str| self.value(key).as_str().unwrap_or_default().to_string();
        base.stages = self
            .value("delivery.stages")
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s.as_str()?.parse().ok())
            .collect();
        base.release_source = match text("delivery.release_source").parse() {
            Ok(ReleaseSource::GithubReleases | ReleaseSource::GithubTags) if !github => {
                defaults.release_source
            }
            Ok(r) => r,
            Err(_) => defaults.release_source,
        };
        base.deploy_source = match text("delivery.deploy_source").parse() {
            Ok(DeploySource::GithubDeployments) if !github => defaults.deploy_source,
            Ok(d) => d,
            Err(_) => defaults.deploy_source,
        };
        base.tag_pattern = Some(text("delivery.tag_pattern")).filter(|t| !t.is_empty());
        base.required_environment = text("delivery.required_environment");
        base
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

    /// `delivery.retarget_stacked`.
    pub fn retarget_stacked(&self) -> bool {
        self.value("delivery.retarget_stacked")
            .as_bool()
            .unwrap_or(true)
    }

    /// `delivery.auto_restack`: `off`, `shadow` or `on`.
    pub fn auto_restack(&self) -> &'static str {
        let v = self.value("delivery.auto_restack");
        AUTO_MERGE_MODES
            .iter()
            .copied()
            .find(|m| v.as_str() == Some(*m))
            .unwrap_or("shadow")
    }

    /// `delivery.register_stacks`.
    pub fn register_stacks(&self) -> bool {
        self.value("delivery.register_stacks")
            .as_bool()
            .unwrap_or(true)
    }

    /// `delivery.pr_checklist`.
    pub fn pr_checklist(&self) -> bool {
        self.value("delivery.pr_checklist")
            .as_bool()
            .unwrap_or(true)
    }

    /// `delivery.pr_checklist_items`: the validated list (empty when unset).
    pub fn pr_checklist_items(&self) -> Value {
        self.value("delivery.pr_checklist_items")
    }

    /// `delivery.write_credential`: `app` (the GitHub App where installed) or `pat`.
    pub fn write_credential(&self) -> &'static str {
        let v = self.value("delivery.write_credential");
        WRITE_CREDENTIALS
            .iter()
            .copied()
            .find(|w| v.as_str() == Some(*w))
            .unwrap_or("app")
    }

    /// `delivery.engine_rules`: the owner word set for each rule named (see
    /// `delivery::engine::owners` for what an unnamed rule gets).
    pub fn engine_rules(&self) -> std::collections::BTreeMap<String, String> {
        self.value("delivery.engine_rules")
            .as_object()
            .map(|o| {
                o.iter()
                    .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `delivery.github_budget_percent`: the engine's share of a credential's rate budget,
    /// 1 to 100.
    pub fn github_budget_percent(&self) -> u8 {
        self.value("delivery.github_budget_percent")
            .as_u64()
            .and_then(|n| u8::try_from(n).ok())
            .filter(|n| (1..=100).contains(n))
            .unwrap_or(DEFAULT_GITHUB_BUDGET_PERCENT)
    }

    /// `delivery.auto_merge`: `off`, `shadow` or `on`.
    pub fn auto_merge(&self) -> &'static str {
        let v = self.value("delivery.auto_merge");
        AUTO_MERGE_MODES
            .iter()
            .copied()
            .find(|m| v.as_str() == Some(*m))
            .unwrap_or("off")
    }

    /// Total admission attempts before auto-merge cools down, including the first.
    pub fn merge_queue_attempts(&self) -> i64 {
        self.value("delivery.merge_queue_attempts")
            .as_i64()
            .unwrap_or(3)
    }

    /// `delivery.auto_merge_tiers`, compiled for `delivery::engine::risk_tiers::classify`.
    /// The presets it names are merged in (`tier_presets::resolve`); one that does not
    /// exist makes every path high risk.
    pub fn auto_merge_tiers(&self) -> crate::delivery::engine::risk_tiers::RiskTiers {
        use crate::delivery::engine::{risk_tiers::RiskTiers, tier_presets};
        let presets = self.auto_merge_presets_with_local();
        match tier_presets::resolve(&self.value("delivery.auto_merge_tiers"), &presets) {
            Ok(r) => RiskTiers::new(&r.high, &r.low, r.default),
            Err(why) => RiskTiers::all_high_because(why),
        }
    }

    /// The owner's custom presets plus the project's approved repo-local presets, keyed for
    /// risk-tier pickers and resolution (`custom:<name>` remains a UI concern).
    pub fn auto_merge_presets_with_local(&self) -> Value {
        let mut presets = self.value("delivery.auto_merge_presets");
        if let Some(custom) = presets.as_object_mut()
            && let Some(local) = self.local_presets.as_object()
        {
            for (name, preset) in local {
                custom.insert(format!("local.{name}"), preset.clone());
            }
        }
        presets
    }

    /// `delivery.pr_labels`: project label mode and optional names.
    pub fn pr_labels(&self) -> Value {
        self.value("delivery.pr_labels")
    }

    /// Whether linked-PR labels may be written to GitHub for this project.
    pub fn pr_labels_live(&self) -> bool {
        self.value("delivery.pr_labels")["mode"].as_str() == Some("live")
    }

    /// `delivery.auto_merge_release_prs`.
    pub fn auto_merge_release_prs(&self) -> bool {
        self.value("delivery.auto_merge_release_prs")
            .as_bool()
            .unwrap_or(false)
    }

    /// `delivery.triage_unlinked_prs`.
    pub fn triage_unlinked_prs(&self) -> bool {
        self.value("delivery.triage_unlinked_prs")
            .as_bool()
            .unwrap_or(false)
    }

    /// `delivery.auto_merge_paused`: set in the owner's defaults only.
    pub fn auto_merge_paused(&self) -> bool {
        self.value("delivery.auto_merge_paused")
            .as_bool()
            .unwrap_or(false)
    }

    /// `delivery.auto_merge_guard`: `off`, `warn` or `pause`.
    pub fn auto_merge_guard(&self) -> &'static str {
        let v = self.value("delivery.auto_merge_guard");
        AUTO_MERGE_GUARD_MODES
            .iter()
            .copied()
            .find(|m| v.as_str() == Some(*m))
            .unwrap_or("warn")
    }

    /// `delivery.approval_max_growth`: percent.
    pub fn approval_max_growth(&self) -> i64 {
        self.value("delivery.approval_max_growth")
            .as_i64()
            .unwrap_or(25)
    }

    /// `delivery.auto_merge_guard_rate`, follow-ups per 1,000 merges.
    pub fn auto_merge_guard_rate(&self) -> i64 {
        self.value("delivery.auto_merge_guard_rate")
            .as_i64()
            .unwrap_or(200)
    }

    /// `delivery.auto_merge_guard_min_merges`.
    pub fn auto_merge_guard_min_merges(&self) -> i64 {
        self.value("delivery.auto_merge_guard_min_merges")
            .as_i64()
            .unwrap_or(20)
    }

    /// `tasks.duplicate_min_score`.
    pub fn duplicate_min_score(&self) -> f64 {
        self.value("tasks.duplicate_min_score")
            .as_f64()
            .unwrap_or(crate::service::duplicates::MIN_SCORE)
    }

    /// `work.stall_minutes`.
    pub fn stall_minutes(&self) -> i64 {
        self.value("work.stall_minutes").as_i64().unwrap_or(30)
    }

    /// `fleet.default_harness`.
    pub fn fleet_default_harness(&self) -> String {
        self.value("fleet.default_harness")
            .as_str()
            .unwrap_or("claude-code")
            .to_string()
    }

    /// `fleet.node`; `None` when blank.
    pub fn fleet_node(&self) -> Option<String> {
        self.value("fleet.node")
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    /// `fleet.labels`.
    pub fn fleet_labels(&self) -> Vec<String> {
        serde_json::from_value(self.value("fleet.labels")).unwrap_or_default()
    }

    /// `sources.trusted_owners`.
    pub fn sources_trusted_owners(&self) -> Vec<String> {
        serde_json::from_value(self.value("sources.trusted_owners")).unwrap_or_default()
    }

    /// The official marketplace's repository (`registry.official_repo`), or `None` when
    /// `registry.official` is off or the repository is not `owner/repo`.
    pub fn official_marketplace(&self) -> Option<String> {
        if self.value("registry.official").as_str() == Some("off") {
            return None;
        }
        let repo = self.value("registry.official_repo");
        let repo = repo.as_str()?.trim();
        // A GitHub owner and name: letters, digits, `-`, `_` and `.`, never `.` or `..`.
        let part = |p: &str| {
            !p.is_empty()
                && p != "."
                && p != ".."
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        };
        let (owner, name) = repo.split_once('/')?;
        (part(owner) && part(name)).then(|| repo.to_owned())
    }

    /// `fleet.auto_dispatch`.
    pub fn fleet_auto_dispatch(&self) -> bool {
        self.value("fleet.auto_dispatch").as_bool().unwrap_or(false)
    }

    /// `fleet.max_runtime_minutes`.
    pub fn fleet_max_runtime_minutes(&self) -> u32 {
        self.value("fleet.max_runtime_minutes")
            .as_u64()
            .map_or(120, |n| n.clamp(10, 1440) as u32)
    }

    /// `fleet.max_retries`.
    pub fn fleet_max_retries(&self) -> u32 {
        self.value("fleet.max_retries")
            .as_u64()
            .map_or(1, |n| n.min(5) as u32)
    }

    /// `fleet.unclaimed_alert_minutes`.
    pub fn fleet_unclaimed_alert_minutes(&self) -> u32 {
        self.value("fleet.unclaimed_alert_minutes")
            .as_u64()
            .map_or(10, |n| n.clamp(1, 1440) as u32)
    }

    /// `fleet.keep_workdir_hours`.
    pub fn fleet_keep_workdir_hours(&self) -> u32 {
        self.value("fleet.keep_workdir_hours")
            .as_u64()
            .map_or(24, |n| n.min(720) as u32)
    }

    /// `fleet.log_retention_days`.
    pub fn fleet_log_retention_days(&self) -> u32 {
        self.value("fleet.log_retention_days")
            .as_u64()
            .map_or(14, |n| n.clamp(1, 365) as u32)
    }

    /// `work.stall_release_hours` (0: never release).
    pub fn stall_release_hours(&self) -> u32 {
        self.value("work.stall_release_hours")
            .as_u64()
            .map_or(24, |n| n.min(720) as u32)
    }

    /// `work.fruitless_release_limit` (0: never park).
    pub fn fruitless_release_limit(&self) -> u32 {
        self.value("work.fruitless_release_limit")
            .as_u64()
            .map_or(3, |n| n.min(50) as u32)
    }

    /// `work.share_followups`.
    pub fn share_followups(&self) -> bool {
        self.value("work.share_followups").as_bool().unwrap_or(true)
    }

    /// `work.followup_owner_grace`, in minutes.
    pub fn followup_owner_grace(&self) -> i64 {
        self.value("work.followup_owner_grace")
            .as_i64()
            .unwrap_or(5)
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
            reminder_minutes: int("work.autonomy_reminder_minutes", 15),
            busy_minutes: int("work.autonomy_busy_minutes", 15),
            limit_percent: int("work.autonomy_limit_percent", 80),
            daily_budget_usd: int("work.autonomy_daily_budget", 20),
        }
    }

    /// The plan auto-approval timing for the resolved user or project settings.
    pub fn plan_auto_policy(&self) -> PlanAutoPolicy {
        let value = self.value("work.plan_auto_approve");
        PlanAutoPolicy {
            mode: PLAN_AUTO_APPROVE_MODES
                .iter()
                .copied()
                .find(|mode| value.as_str() == Some(*mode))
                .unwrap_or("off"),
        }
    }

    /// `work.plan_low`: the extra low-risk globs for automatic plan approval.
    pub fn plan_low(&self) -> Vec<String> {
        self.value("work.plan_low")
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|g| g.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `work.autonomy_daily_budget_all` in whole US dollars: `None` when it is 0 (no
    /// owner-wide budget).
    pub fn autonomy_budget_all_usd(&self) -> Option<u32> {
        self.value("work.autonomy_daily_budget_all")
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0)
    }

    /// The model `work.planning_model` sets for `harness`; `None` for `best` or none set.
    pub fn planning_model_set(&self, harness: &str) -> Option<String> {
        self.value("work.planning_model")[harness]
            .as_str()
            .filter(|m| *m != "best")
            .map(str::to_string)
    }

    /// `work.planning_model` for `harness`: its model, or for `best` (or none set) the best
    /// of `reported` (`best_planning_model`); `None` means the agent's most capable model.
    pub fn planning_model(
        &self,
        harness: &str,
        reported: &[crate::store::ReportedModel],
    ) -> Option<String> {
        self.planning_model_set(harness)
            .or_else(|| best_planning_model(harness, reported))
    }

    /// `work.max_parallel_builds`: the most live `claimed` leases (not `planning` ones) and
    /// subagents one session may hold and still be given new work (queue routing, pick up, chain), and autonomy's
    /// busy-session limit per machine.
    pub fn max_parallel_builds(&self) -> u32 {
        self.value("work.max_parallel_builds")
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(3)
    }

    /// `work.max_parallel_plans`: the most live `planning` leases one session may hold and
    /// still be routed a task that needs a plan (which skips `work.max_parallel_builds`).
    pub fn max_parallel_plans(&self) -> u32 {
        self.value("work.max_parallel_plans")
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(2)
    }

    /// `review.max_rounds`.
    pub fn review_max_rounds(&self) -> i64 {
        self.value("review.max_rounds").as_i64().unwrap_or(5)
    }

    /// `review.first_round_wait`: how long the reviewer has for its own first round.
    pub fn review_first_round_wait(&self) -> time::Duration {
        time::Duration::minutes(self.value("review.first_round_wait").as_i64().unwrap_or(15))
    }

    /// `review.request_message`: the text of Axle's review request.
    pub fn review_request_message(&self) -> String {
        self.value("review.request_message")
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(DEFAULT_REVIEW_REQUEST_MESSAGE)
            .to_string()
    }

    /// `review.request_as`: `app`, `pat` or `none`.
    pub fn review_request_as(&self) -> &'static str {
        let v = self.value("review.request_as");
        REVIEW_REQUEST_AS
            .iter()
            .copied()
            .find(|w| v.as_str() == Some(*w))
            .unwrap_or("app")
    }

    /// `review.reply_as`: `app`, `pat` or `agent`.
    pub fn review_reply_as(&self) -> &'static str {
        let v = self.value("review.reply_as");
        REVIEW_REPLY_AS
            .iter()
            .copied()
            .find(|w| v.as_str() == Some(*w))
            .unwrap_or("app")
    }

    /// `review.reviewer_login`: the account whose review answers a request.
    pub fn reviewer_login(&self) -> String {
        self.value("review.reviewer_login")
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(DEFAULT_REVIEWER_LOGIN)
            .to_string()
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

    /// `review.source`: `github`, `local` or `either`.
    pub fn review_source(&self) -> &'static str {
        let v = self.value("review.source");
        REVIEW_SOURCES
            .iter()
            .copied()
            .find(|r| v.as_str() == Some(*r))
            .unwrap_or("github")
    }

    /// `guardrails.enforce`: `off`, `warn` or `block`.
    pub fn guardrails_enforce(&self) -> &'static str {
        let v = self.value("guardrails.enforce");
        GUARDRAIL_MODES
            .iter()
            .copied()
            .find(|m| v.as_str() == Some(*m))
            .unwrap_or("off")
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

    /// `needs_you.question_stale_days`: the visual age threshold for an unanswered human
    /// question; `None` means never. Staleness does not change task state or send reminders.
    pub fn question_stale_days(&self) -> Option<i64> {
        self.value("needs_you.question_stale_days")
            .as_str()
            .and_then(|value| value.parse().ok())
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
                    "source": e.source_label(),
                    "enforced": e.spec.enforced,
                }),
            );
        }
        Value::Object(out)
    }
}

// ---------------------------------------------------------------- config files

/// A config file that sets a layer: the workspace repo's `axle.toml` or a repo's
/// `.axle/config.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigFile {
    Workspace,
    Repo,
}

impl ConfigFile {
    pub fn path(self) -> &'static str {
        match self {
            Self::Workspace => "axle.toml",
            Self::Repo => ".axle/config.toml",
        }
    }
}

/// The largest config file read; a bigger one is refused.
pub const MAX_CONFIG_FILE: usize = 128 * 1024;

/// What a config file sets: canonical values by registered key, and the locked keys.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParsedConfig {
    pub settings: Map<String, Value>,
    pub lock: Vec<String>,
    /// Pinned registry subscriptions declared by this file.
    pub registries: Vec<Value>,
    /// Extension enable/disable declarations from this file.
    pub extensions: Value,
    /// A repo file's own declarative rules (`[[extension]]`, `local.*`), as stored.
    pub local_rules: Vec<Value>,
    /// Repo-local tier-two risk presets from `.axle/presets/<name>.toml`.
    pub local_presets: Map<String, Value>,
    /// Agent context sources this file subscribes to (`[[sources]]`), as stored.
    pub sources: Vec<Value>,
    /// A repo file's `[context]`: the sources and skills it turns off for its project.
    pub context: Value,
}

/// Parses the repo-local risk presets from a synced commit. Names are file stems; only the
/// tier-two fields are accepted, so these files cannot grant network access or actions.
pub const MAX_LOCAL_PRESETS: usize = 50;

pub fn parse_local_presets(files: &[(String, String)]) -> Result<Map<String, Value>, Vec<String>> {
    let mut out = Map::new();
    let mut errors = Vec::new();
    if files.len() > MAX_LOCAL_PRESETS {
        errors.push(format!(
            "a repo may declare at most {MAX_LOCAL_PRESETS} local presets"
        ));
        return Err(errors);
    }
    for (path, text) in files {
        let Some(name) = path
            .strip_prefix(".axle/presets/")
            .and_then(|s| s.strip_suffix(".toml"))
        else {
            errors.push(format!(
                "{path}: preset path must be .axle/presets/<name>.toml"
            ));
            continue;
        };
        if name.is_empty()
            || name.len() > 40
            || !name.as_bytes()[0].is_ascii_alphanumeric()
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_".contains(&b))
        {
            errors.push(format!(
                "{path}: preset name must be lower-case letters, digits, _ or -"
            ));
            continue;
        }
        if text.len() > 16 * 1024 {
            errors.push(format!("{path}: preset is over 16 KiB"));
            continue;
        }
        let doc: toml::Table = match text.parse() {
            Ok(v) => v,
            Err(e) => {
                errors.push(format!("{path}: {e}"));
                continue;
            }
        };
        if doc.keys().any(|k| {
            !["name", "description", "default", "high", "low", "detect"].contains(&k.as_str())
        }) {
            errors.push(format!(
                "{path}: only name, description, default, high, low and detect are allowed"
            ));
            continue;
        }
        let mut value = serde_json::to_value(&doc).unwrap_or(Value::Null);
        let string = |k: &str| value.get(k).and_then(Value::as_str).is_some();
        let globs = |k: &str| {
            value
                .get(k)
                .and_then(Value::as_array)
                .is_some_and(|a| a.len() <= 200 && a.iter().all(Value::is_string))
        };
        if !string("name")
            || !string("description")
            || value["name"].as_str() != Some(name)
            || !matches!(value["default"].as_str(), Some("low" | "high"))
            || !globs("high")
            || !globs("low")
            || value.get("detect").is_some_and(|v| {
                !v.as_array().is_some_and(|a| {
                    a.iter().all(|d| {
                        d.get("file").is_some_and(Value::is_string)
                            && d.as_object().is_some_and(|o| {
                                o.keys().all(|k| ["file", "contains"].contains(&k.as_str()))
                                    && o.get("contains").is_none_or(Value::is_string)
                            })
                    })
                })
            })
        {
            errors.push(format!("{path}: invalid tier-two preset fields"));
            continue;
        }
        let mut normalized = true;
        for key in ["high", "low"] {
            let canonical = value[key]
                .as_array()
                .expect("validated list")
                .iter()
                .filter_map(Value::as_str)
                .map(crate::store::normalize_glob)
                .collect::<Result<Vec<_>, _>>();
            match canonical {
                Ok(items) => value[key] = json!(items),
                Err(why) => {
                    errors.push(format!("{path}: invalid {key} glob: {why}"));
                    normalized = false;
                }
            }
        }
        if !normalized {
            continue;
        }
        if out.insert(name.to_string(), value).is_some() {
            errors.push(format!("{path}: duplicate preset name"));
        }
    }
    if errors.is_empty() {
        Ok(out)
    } else {
        Err(errors)
    }
}

/// Reads `text` as `file`. Any problem refuses the whole file, with every reason: a parse
/// error, a missing or unknown `version`, an unknown key, a bad value, a key no file may set
/// (`from_file`), and in a repo file a key that is not per project, `lock` or `[[registry]]`.
pub fn parse_config(file: ConfigFile, text: &str) -> Result<ParsedConfig, Vec<String>> {
    if text.len() > MAX_CONFIG_FILE {
        return Err(vec![format!(
            "{} is over {} KiB",
            file.path(),
            MAX_CONFIG_FILE / 1024
        )]);
    }
    let doc: toml::Table = text
        .parse()
        .map_err(|e: toml::de::Error| vec![e.to_string()])?;
    let mut errors = Vec::new();
    let mut out = ParsedConfig {
        extensions: json!({}),
        ..Default::default()
    };
    if !doc.contains_key("version") {
        errors.push("version is missing: start the file with version = 1".to_string());
    }
    for (name, v) in &doc {
        match (name.as_str(), file) {
            ("version", _) => {
                if v.as_integer() != Some(1) {
                    errors.push(format!("version {v} is not supported: use version = 1"));
                }
            }
            ("settings", _) => match v.as_table() {
                Some(t) => walk_settings(file, "", t, &mut out.settings, &mut errors),
                None => errors.push("settings must be a table".to_string()),
            },
            ("lock", ConfigFile::Workspace) => {
                out.lock = lock_list(v, &mut errors);
            }
            ("registry", _) => {
                match v {
                    toml::Value::Array(items) => {
                        for (i, item) in items.iter().enumerate() {
                            let Some(table) = item.as_table() else {
                                errors.push(format!("registry entry {} must be a table", i + 1));
                                continue;
                            };
                            let Some(repo) = table.get("repo").and_then(toml::Value::as_str) else {
                                errors.push(format!("registry entry {} needs repo", i + 1));
                                continue;
                            };
                            let rev = table.get("rev").and_then(toml::Value::as_str);
                            let repo_ok = repo.split_once('/').is_some_and(|(owner, name)| {
                                let segment_ok = |s: &str| {
                                    !s.is_empty()
                                        && s != "."
                                        && s != ".."
                                        && s.bytes().all(|b| {
                                            b.is_ascii_alphanumeric() || b"-_.".contains(&b)
                                        })
                                };
                                segment_ok(owner) && segment_ok(name)
                            });
                            if table.keys().any(|k| !["repo", "rev"].contains(&k.as_str()))
                                || !repo_ok
                                || rev.is_none_or(|r| {
                                    r.len() < 40 || !r.bytes().all(|b| b.is_ascii_hexdigit())
                                })
                            {
                                errors.push(format!("registry entry {} needs repo = owner/repo and a full pinned rev", i + 1));
                                continue;
                            }
                            out.registries
                                .push(serde_json::to_value(item).unwrap_or(Value::Null));
                        }
                    }
                    _ => errors.push("registry must be an array of tables".into()),
                }
            }
            ("extensions", _) => match v.as_table() {
                Some(t) => {
                    for key in ["enable", "disable", "live"] {
                        if let Some(values) = t.get(key)
                            && !values
                                .as_array()
                                .is_some_and(|a| a.iter().all(toml::Value::is_str))
                        {
                            errors.push(format!("extensions.{key} must be a list of names"));
                        }
                    }
                    let enabled = t
                        .get("enable")
                        .and_then(toml::Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(toml::Value::as_str)
                        .collect::<Vec<_>>();
                    let disabled = t
                        .get("disable")
                        .and_then(toml::Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(toml::Value::as_str)
                        .collect::<Vec<_>>();
                    if enabled.iter().any(|name| disabled.contains(name)) {
                        errors.push("an extension may not be in both enable and disable".into());
                    }
                    if t.keys()
                        .any(|k| !["enable", "disable", "live"].contains(&k.as_str()))
                    {
                        errors.push("extensions may contain only enable, disable and live".into());
                    }
                    out.extensions = serde_json::to_value(v).unwrap_or(Value::Null);
                }
                None => errors.push("extensions must be a table".into()),
            },
            ("sources", _) => out.sources = source_list(file, v, &mut errors),
            ("context", ConfigFile::Repo) => out.context = context_table(v, &mut errors),
            ("extension", ConfigFile::Repo) => out.local_rules = local_rules(v, &mut errors),
            // Read only by `axl worktree` on the machine; checked here, never a setting.
            ("worktree", ConfigFile::Repo) => {
                if let Err(errs) = crate::cli::worktree::parse_table(v) {
                    errors.extend(errs);
                }
            }
            (other, _) => errors.push(format!("{} may not hold {other:?}", file.path())),
        }
    }
    live_rules(&mut out, &mut errors);
    if errors.is_empty() {
        Ok(out)
    } else {
        Err(errors)
    }
}

/// Whether `repo` is `owner/name` with GitHub's characters in each part.
fn valid_repo_name(repo: &str) -> bool {
    repo.split_once('/').is_some_and(|(owner, name)| {
        let segment_ok = |s: &str| {
            !s.is_empty()
                && s != "."
                && s != ".."
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        };
        segment_ok(owner) && segment_ok(name)
    })
}

/// The most `[[sources]]` one file may declare.
pub const MAX_FILE_SOURCES: usize = 50;

/// `[[sources]]`: each pinned to a full commit `rev` (a moved ref is a file change, which the
/// owner reviews). `applies_to` (`"all"`, the default, or project keys) is the workspace
/// file's alone; a repo file's sources apply to its own project.
fn source_list(file: ConfigFile, v: &toml::Value, errors: &mut Vec<String>) -> Vec<Value> {
    let Some(items) = v.as_array() else {
        errors.push("sources must be an array of tables ([[sources]])".into());
        return vec![];
    };
    if items.len() > MAX_FILE_SOURCES {
        errors.push(format!(
            "a file declares at most {MAX_FILE_SOURCES} sources"
        ));
        return vec![];
    }
    let mut out: Vec<Value> = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let at = format!("sources entry {}", i + 1);
        let Some(t) = item.as_table() else {
            errors.push(format!("{at} must be a table"));
            continue;
        };
        let before = errors.len();
        let str_of = |k: &str| t.get(k).and_then(toml::Value::as_str);
        if let Some(k) = t
            .keys()
            .find(|k| !["repo", "path", "ref", "rev", "mode", "applies_to"].contains(&k.as_str()))
        {
            errors.push(format!("{at}: unknown field {k:?}"));
        }
        let repo = str_of("repo").unwrap_or("");
        if !valid_repo_name(repo) {
            errors.push(format!("{at}: repo must be owner/repo"));
        } else if out.iter().any(|s| {
            s["repo"]
                .as_str()
                .is_some_and(|r| r.eq_ignore_ascii_case(repo))
        }) {
            errors.push(format!("{at}: {repo} is listed twice"));
        }
        if !str_of("rev").is_some_and(|r| r.len() == 40 && r.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            errors.push(format!("{at}: rev must be a full 40-character commit SHA"));
        }
        let path = str_of("path").unwrap_or("").trim_matches('/');
        if t.get("path").is_some_and(|p| !p.is_str())
            || (!path.is_empty()
                && path
                    .split('/')
                    .any(|p| p.is_empty() || p == "." || p == ".."))
        {
            errors.push(format!("{at}: path must be a relative directory"));
        }
        if t.get("ref").is_some_and(|r| !r.is_str()) {
            errors.push(format!("{at}: ref must be a string"));
        }
        let mode = str_of("mode").unwrap_or("auto");
        if t.get("mode").is_some_and(|m| !m.is_str())
            || !["auto", "serve", "install"].contains(&mode)
        {
            errors.push(format!("{at}: mode must be auto, serve or install"));
        }
        let applies_to = match (file, t.get("applies_to")) {
            (ConfigFile::Repo, Some(_)) => {
                errors.push(format!(
                    "{at}: applies_to is set in the workspace repo's axle.toml only; a repo \
                     file's sources apply to its own project"
                ));
                Value::Null
            }
            (ConfigFile::Repo, None) => Value::Null,
            (ConfigFile::Workspace, None) => json!("all"),
            (ConfigFile::Workspace, Some(toml::Value::String(s))) if s == "all" => json!("all"),
            (ConfigFile::Workspace, Some(toml::Value::Array(a)))
                if !a.is_empty()
                    && a.iter()
                        .all(|p| p.as_str().is_some_and(|p| !p.trim().is_empty())) =>
            {
                serde_json::to_value(a).unwrap_or(Value::Null)
            }
            (ConfigFile::Workspace, Some(_)) => {
                errors.push(format!(
                    "{at}: applies_to must be \"all\" or a list of projects"
                ));
                Value::Null
            }
        };
        if errors.len() == before {
            let mut entry = json!({
                "repo": repo,
                "path": path,
                "ref": str_of("ref").unwrap_or(""),
                "rev": str_of("rev").unwrap_or("").to_ascii_lowercase(),
                "mode": mode,
            });
            if !applies_to.is_null() {
                entry["applies_to"] = applies_to;
            }
            out.push(entry);
        }
    }
    out
}

/// A repo file's `[context]`: `disable` (sources, `owner/repo`) and `disable_skills` (skill
/// names) it turns off for its project.
fn context_table(v: &toml::Value, errors: &mut Vec<String>) -> Value {
    let Some(t) = v.as_table() else {
        errors.push("context must be a table".into());
        return Value::Null;
    };
    if t.keys()
        .any(|k| !["disable", "disable_skills"].contains(&k.as_str()))
    {
        errors.push("context may contain only disable and disable_skills".into());
    }
    let skill_ok = |s: &str| {
        !s.is_empty()
            && s.len() <= 64
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
    };
    let mut out = json!({});
    for (key, ok, what) in [
        (
            "disable",
            &valid_repo_name as &dyn Fn(&str) -> bool,
            "owner/repo sources",
        ),
        (
            "disable_skills",
            &skill_ok as &dyn Fn(&str) -> bool,
            "skill names",
        ),
    ] {
        let Some(list) = t.get(key) else { continue };
        let names: Option<Vec<&str>> = list
            .as_array()
            .and_then(|a| a.iter().map(toml::Value::as_str).collect());
        match names {
            Some(names) if names.iter().all(|n| ok(n)) => {
                let mut names: Vec<&str> = names;
                names.sort_unstable();
                names.dedup();
                out[key] = json!(names);
            }
            _ => errors.push(format!("context.{key} must be a list of {what}")),
        }
    }
    out
}

/// Checks `[extensions] live`: each name must be enabled and a `local.*` rule this file
/// declares. It records each live rule's checksum as `extensions.live_rules`, so an edit to
/// a live rule's body changes the reviewed `extensions` value and waits for the owner too.
fn live_rules(out: &mut ParsedConfig, errors: &mut Vec<String>) {
    let names = |key: &str| -> Vec<String> {
        out.extensions[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    };
    let (live, enabled) = (names("live"), names("enable"));
    let mut pinned = Map::new();
    for name in &live {
        let rule = out.local_rules.iter().find(|r| r["name"] == name.as_str());
        if !name.starts_with("local.") || rule.is_none() {
            errors.push(format!(
                "extensions.live: {name} is not a local.* rule this file declares; only a \
                 repo-local rule goes live here (a registry rule goes live by its approval)"
            ));
        } else if !enabled.contains(name) {
            errors.push(format!(
                "extensions.live: {name} must also be in extensions.enable"
            ));
        } else if let Some(r) = rule {
            pinned.insert(name.clone(), r["checksum"].clone());
        }
    }
    // Only a file that names `live` gets the key, so older files keep their reviewed value.
    if !live.is_empty() {
        out.extensions["live_rules"] = Value::Object(pinned);
    }
}

/// The most `[[extension]]` entries a repo file may declare.
pub const MAX_LOCAL_RULES: usize = 50;

/// A repo file's `[[extension]]` entries: tier 2 declarative rules named `local.*`, nothing
/// that calls out. Each is stored with a checksum of its canonical form.
fn local_rules(v: &toml::Value, errors: &mut Vec<String>) -> Vec<Value> {
    use crate::delivery::engine::decide::registry_rule::parse_rule;
    let Some(items) = v.as_array() else {
        errors.push("extension must be an array of tables ([[extension]])".into());
        return vec![];
    };
    if items.len() > MAX_LOCAL_RULES {
        errors.push(format!(
            "a repo file declares at most {MAX_LOCAL_RULES} extensions"
        ));
        return vec![];
    }
    let mut out = Vec::new();
    let mut names = std::collections::HashSet::new();
    for (i, item) in items.iter().enumerate() {
        let json = match serde_json::to_value(item) {
            Ok(v @ Value::Object(_)) => crate::service::registry::canonical(&v),
            _ => {
                errors.push(format!("extension {} must be a table", i + 1));
                continue;
            }
        };
        let fields = json.as_object().expect("an object");
        let name = fields.get("name").and_then(Value::as_str).unwrap_or("");
        let at = if name.is_empty() {
            format!("extension {}", i + 1)
        } else {
            name.to_string()
        };
        let before = errors.len();
        if !name.starts_with("local.") || !crate::service::registry::valid_name(name) {
            errors.push(format!(
                "{at}: a repo file's extension name must be local.<name> in lower case"
            ));
        } else if !names.insert(name.to_string()) {
            errors.push(format!("{at}: declared twice"));
        }
        let permissions = fields.get("permissions");
        let words: Vec<&str> = permissions
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if words.iter().any(|p| p.starts_with("net:")) {
            errors.push(format!(
                "{at}: a repo file cannot declare net: permissions; network access comes only \
                 from a registry or the workspace repo"
            ));
        }
        if permissions.is_some_and(|p| {
            p.as_array().is_none_or(|a| a.len() != words.len())
                || words.iter().any(|w| {
                    !w.starts_with("net:")
                        && ![
                            "pr.read_meta",
                            "pr.read_files",
                            "pr.comment",
                            "pr.label",
                            "task.note",
                        ]
                        .contains(w)
                })
        }) {
            errors.push(format!(
                "{at}: unknown permissions {permissions:?}",
                permissions = words
            ));
        }
        match fields.get("kind").and_then(Value::as_str) {
            Some("rule") => {}
            Some(kind) => errors.push(format!(
                "{at}: a repo file may declare only kind = \"rule\" extensions (tier 2); a \
                 {kind:?} comes from a registry or the workspace repo"
            )),
            None => errors.push(format!("{at}: kind = \"rule\" is required")),
        }
        if let Some(k) = fields.keys().find(|k| {
            ![
                "name",
                "kind",
                "description",
                "permissions",
                "when",
                "action",
            ]
            .contains(&k.as_str())
        }) {
            errors.push(format!("{at}: unknown field {k:?}"));
        }
        if let Err(why) = parse_rule(fields).and_then(|(_, action)| {
            crate::delivery::engine::decide::registry_rule::check_permission(&action, &words)
        }) {
            errors.push(format!("{at}: {why}"));
        }
        if errors.len() == before {
            let checksum = format!(
                "sha256:{}",
                crate::service::registry::sha256_hex(json.to_string().as_bytes())
            );
            out.push(json!({
                "name": name,
                "checksum": checksum,
                "permissions": words,
                "when": fields["when"],
                "action": fields["action"],
            }));
        }
    }
    out
}

/// `lock`'s keys. `source:` entries lock sources (a later step) and pass unchecked.
fn lock_list(v: &toml::Value, errors: &mut Vec<String>) -> Vec<String> {
    let Some(items) = v.as_array() else {
        errors.push("lock must be a list of keys".to_string());
        return vec![];
    };
    let mut out = Vec::new();
    for item in items {
        let Some(key) = item.as_str() else {
            errors.push(format!("lock entry {item} is not a key"));
            continue;
        };
        if key.starts_with("source:") {
            out.push(key.to_string());
            continue;
        }
        match spec(key) {
            None => errors.push(format!("lock names an unknown setting {key:?}")),
            Some(s) if !s.from_file => {
                errors.push(format!("{key} can never be set or locked from a file"));
            }
            // The kill switch writes the project row; a lock would make it a no-op.
            Some(s) if s.key == "work.autonomy" => errors.push(
                "work.autonomy cannot be locked: the autonomy kill switch must always stop it"
                    .to_string(),
            ),
            Some(s) if !out.iter().any(|k| k == s.key) => out.push(s.key.to_string()),
            Some(_) => {}
        }
    }
    out
}

/// Walks `[settings]`: a dotted path that equals a registered key ends the walk there, and
/// the subtree is the value (so object-valued keys read from nested tables). No registered
/// key is a dotted prefix of another, so this is unambiguous.
fn walk_settings(
    file: ConfigFile,
    prefix: &str,
    table: &toml::Table,
    out: &mut Map<String, Value>,
    errors: &mut Vec<String>,
) {
    for (k, v) in table {
        let path = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        let Some(spec) = spec(&path) else {
            match v.as_table() {
                Some(t) if !t.is_empty() => walk_settings(file, &path, t, out, errors),
                _ => errors.push(format!("unknown setting {path:?}")),
            }
            continue;
        };
        if !spec.from_file {
            errors.push(format!("{path} can never be set from a file"));
            continue;
        }
        if file == ConfigFile::Repo && !spec.per_project {
            errors.push(format!(
                "{path} is set for the whole workspace only, not in {}",
                file.path()
            ));
            continue;
        }
        let checked = serde_json::to_value(v)
            .map_err(|e| e.to_string())
            .and_then(|v| spec.validate(&v));
        match checked {
            Ok(value) => {
                if out.insert(spec.key.to_string(), value).is_some() {
                    errors.push(format!("{path} is set twice"));
                }
            }
            Err(why) => errors.push(format!("{path} {why}")),
        }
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
    fn embeddings_environment_defaults_are_visible_and_user_overridable() {
        let values = [
            ("AXL_KNOWLEDGE_EMBEDDINGS_PROVIDER", "openai"),
            // The old endpoint/model names are ignored even when set.
            ("AXL_FINDINGS_EMBEDDINGS_ENDPOINT", "http://old:8080"),
            ("AXL_FINDINGS_EMBEDDINGS_MODEL", "old-model"),
            ("AXL_KNOWLEDGE_EMBEDDINGS_ENDPOINT", "http://tei:8080"),
            ("AXL_KNOWLEDGE_EMBEDDINGS_MODEL", "BAAI/bge-small-en-v1.5"),
        ];
        let fallback = embeddings_fallback_from_env(|name| {
            values
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_string())
        });
        let defaults = Effective::resolve_with_defaults(
            &[],
            None,
            &FileLayers::default(),
            &[
                (
                    "knowledge.embeddings_provider",
                    json!(fallback[0].as_deref().unwrap_or("off")),
                ),
                (
                    "knowledge.embeddings_endpoint",
                    json!(fallback[1].as_deref().unwrap_or("auto")),
                ),
                (
                    "knowledge.embeddings_model",
                    json!(fallback[2].as_deref().unwrap_or("auto")),
                ),
            ],
        );
        for (key, value) in [
            ("knowledge.embeddings_provider", "openai"),
            ("knowledge.embeddings_endpoint", "http://tei:8080"),
            ("knowledge.embeddings_model", "BAAI/bge-small-en-v1.5"),
        ] {
            let setting = defaults.get(key).unwrap();
            assert_eq!(setting.source, Source::Default);
            assert_eq!(setting.value, json!(value));
        }
        let unset_env = embeddings_fallback_from_env(|_| None);
        assert_eq!(unset_env, [None, None, None]);
        let unset = Effective::resolve_with_defaults(&[], None, &FileLayers::default(), &[]);
        for (key, value) in [
            ("knowledge.embeddings_provider", "off"),
            ("knowledge.embeddings_endpoint", "auto"),
            ("knowledge.embeddings_model", "auto"),
        ] {
            let setting = unset.get(key).unwrap();
            assert_eq!(setting.source, Source::Default);
            assert_eq!(setting.value, json!(value));
        }
        let saved = Effective::resolve_with_defaults(
            &[row("knowledge.embeddings_model", json!("custom-model"))],
            None,
            &FileLayers::default(),
            &[("knowledge.embeddings_model", json!(fallback[2]))],
        );
        assert_eq!(
            saved.get("knowledge.embeddings_model").unwrap().source,
            Source::User
        );
        assert_eq!(
            saved.get("knowledge.embeddings_model").unwrap().value,
            json!("custom-model")
        );
        // Stored rows under the removed name are ignored.
        let old = Effective::resolve(
            &[row("findings.embeddings_model", json!("old-model"))],
            None,
        );
        let e = old.get("knowledge.embeddings_model").unwrap();
        assert_eq!((e.source, &e.value), (Source::Default, &json!("auto")));
        let both = Effective::resolve(
            &[
                row("findings.embeddings_model", json!("old-model")),
                row("knowledge.embeddings_model", json!("new-model")),
            ],
            None,
        );
        let e = both.get("knowledge.embeddings_model").unwrap();
        assert_eq!(&e.value, &json!("new-model"));
    }

    #[test]
    fn write_credential_setting() {
        assert_eq!(Effective::defaults().write_credential(), "app");
        let project = SettingScope::Project(ProjectId::new());
        assert!(check(project, "delivery.write_credential", &json!("pat")).is_ok());
        assert!(
            check(
                SettingScope::User,
                "delivery.write_credential",
                &json!("app")
            )
            .is_ok()
        );
        assert!(check(project, "delivery.write_credential", &json!("auto")).is_err());
        assert!(check(project, "delivery.write_credential", &json!(true)).is_err());
        let rows = [row("delivery.write_credential", json!("pat"))];
        assert_eq!(
            Effective::resolve(&[], Some(&rows)).write_credential(),
            "pat"
        );
    }

    #[test]
    fn github_budget_percent_setting() {
        assert_eq!(Effective::defaults().github_budget_percent(), 60);
        let key = "delivery.github_budget_percent";
        let project = SettingScope::Project(ProjectId::new());
        for ok in [1, 35, 100] {
            assert!(check(project, key, &json!(ok)).is_ok(), "{ok}");
            assert!(check(SettingScope::User, key, &json!(ok)).is_ok(), "{ok}");
        }
        for bad in [json!(0), json!(101), json!(-5), json!(20.5), json!("40")] {
            let err = check(project, key, &bad).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("{key} must be a whole number from 1 to 100"),
                "{bad}"
            );
        }
        let user = [row(key, json!(40))];
        let rows = [row(key, json!(25))];
        assert_eq!(Effective::resolve(&user, None).github_budget_percent(), 40);
        let e = Effective::resolve(&user, Some(&rows));
        assert_eq!(e.github_budget_percent(), 25);
        assert_eq!(e.get(key).unwrap().source, Source::Project);
        // A stored value the registry no longer accepts reads as the default.
        let stale = [row(key, json!(0))];
        assert_eq!(Effective::resolve(&stale, None).github_budget_percent(), 60);
    }

    #[test]
    fn review_request_settings() {
        let d = Effective::defaults();
        assert_eq!(d.review_request_message(), "@codex review");
        assert_eq!(d.review_request_as(), "app");
        assert_eq!(d.review_reply_as(), "app");
        assert_eq!(d.reviewer_login(), "chatgpt-codex-connector[bot]");
        let project = SettingScope::Project(ProjectId::new());
        // The message: trimmed, not empty, bounded, no control characters but line breaks.
        let (_, v) = check(
            project,
            "review.request_message",
            &json!("  /gemini review "),
        )
        .unwrap();
        assert_eq!(v, json!("/gemini review"));
        assert!(check(project, "review.request_message", &json!("   ")).is_err());
        assert!(check(project, "review.request_message", &json!(7)).is_err());
        let long = "x".repeat(MAX_REVIEW_REQUEST_MESSAGE + 1);
        assert!(check(project, "review.request_message", &json!(long)).is_err());
        assert!(check(project, "review.request_message", &json!("a\u{7}b")).is_err());
        assert!(
            check(
                project,
                "review.request_message",
                &json!("@a review\nplease")
            )
            .is_ok()
        );
        // Who posts it.
        assert!(check(project, "review.request_as", &json!("pat")).is_ok());
        assert!(check(project, "review.request_as", &json!("none")).is_ok());
        assert!(check(project, "review.request_as", &json!("bot")).is_err());
        for ok in ["app", "pat", "agent"] {
            assert!(check(project, "review.reply_as", &json!(ok)).is_ok());
        }
        assert!(check(project, "review.reply_as", &json!("none")).is_err());
        let reply = [row("review.reply_as", json!("agent"))];
        assert_eq!(
            Effective::resolve(&[], Some(&reply)).review_reply_as(),
            "agent"
        );
        // The reviewer's login, with or without [bot].
        for ok in ["coderabbitai[bot]", "octo-cat", "gemini-code-assist"] {
            assert!(
                check(project, "review.reviewer_login", &json!(ok)).is_ok(),
                "{ok}"
            );
        }
        for bad in ["", "[bot]", "-octo", "octo cat", "a/b", &"x".repeat(40)] {
            assert!(
                check(project, "review.reviewer_login", &json!(bad)).is_err(),
                "{bad}"
            );
        }
        let rows = [
            row("review.request_message", json!("@coderabbitai review")),
            row("review.request_as", json!("pat")),
            row("review.reviewer_login", json!("coderabbitai[bot]")),
        ];
        let e = Effective::resolve(&[], Some(&rows));
        assert_eq!(e.review_request_message(), "@coderabbitai review");
        assert_eq!(e.review_request_as(), "pat");
        assert_eq!(e.reviewer_login(), "coderabbitai[bot]");
        let none = [row("review.request_as", json!("none"))];
        assert_eq!(
            Effective::resolve(&[], Some(&none)).review_request_as(),
            "none"
        );
        // The tooltip's words are the help's too.
        assert!(
            spec("review.request_as")
                .unwrap()
                .help
                .contains(REVIEW_REQUEST_AS_TIP)
        );
    }

    #[test]
    fn auto_merge_settings() {
        let d = Effective::defaults();
        assert_eq!(d.auto_merge(), "off");
        assert_eq!(d.merge_queue_attempts(), 3);
        assert!(!d.auto_merge_release_prs());
        assert!(!d.auto_merge_paused());
        // The follow-up guard: warn on 200 per 1,000 over at least 20 merges by default.
        assert_eq!(d.auto_merge_guard(), "warn");
        assert_eq!(d.auto_merge_guard_rate(), 200);
        assert_eq!(d.auto_merge_guard_min_merges(), 20);
        let project = SettingScope::Project(ProjectId::new());
        for ok in AUTO_MERGE_GUARD_MODES {
            assert!(check(project, "delivery.auto_merge_guard", &json!(ok)).is_ok());
        }
        assert!(check(project, "delivery.auto_merge_guard", &json!("on")).is_err());
        assert!(check(project, "delivery.auto_merge_guard_rate", &json!(0)).is_err());
        assert!(check(project, "delivery.auto_merge_guard_rate", &json!(1000)).is_ok());
        assert!(check(project, "delivery.auto_merge_guard_min_merges", &json!(4)).is_err());
        // The mode: off, shadow or on.
        for ok in AUTO_MERGE_MODES {
            assert!(
                check(project, "delivery.auto_merge", &json!(ok)).is_ok(),
                "{ok}"
            );
        }
        for bad in [json!("auto"), json!(true), json!(""), json!(null)] {
            assert!(
                check(project, "delivery.auto_merge", &bad).is_err(),
                "{bad}"
            );
        }
        // Release PRs per project; the pause in the owner's defaults only.
        assert!(check(project, "delivery.auto_merge_release_prs", &json!(true)).is_ok());
        assert!(check(project, "delivery.auto_merge_release_prs", &json!("yes")).is_err());
        assert!(
            check(
                SettingScope::User,
                "delivery.auto_merge_paused",
                &json!(true)
            )
            .is_ok()
        );
        assert_eq!(
            check(project, "delivery.auto_merge_paused", &json!(true)).unwrap_err(),
            SettingError::UserOnly("delivery.auto_merge_paused")
        );
        for key in [
            "delivery.auto_merge",
            "delivery.auto_merge_tiers",
            "delivery.auto_merge_release_prs",
            "delivery.auto_merge_paused",
        ] {
            assert!(spec(key).unwrap().enforced, "{key} is acted on");
        }
        // A project row for the pause is ignored; the owner's counts everywhere.
        let user = [
            row("delivery.auto_merge_paused", json!(true)),
            row("delivery.auto_merge", json!("shadow")),
        ];
        let rows = [
            row("delivery.auto_merge_paused", json!(false)),
            row("delivery.auto_merge", json!("on")),
            row("delivery.auto_merge_release_prs", json!(true)),
        ];
        let e = Effective::resolve(&user, Some(&rows));
        assert!(e.auto_merge_paused());
        assert_eq!(e.auto_merge(), "on");
        assert!(e.auto_merge_release_prs());
        assert_eq!(Effective::resolve(&user, None).auto_merge(), "shadow");
    }

    /// The Settings list editor's lines: trimmed, blanks and duplicates dropped, normalised
    /// as the setting stores them, and a bad line named by list and number.
    #[test]
    fn risk_tiers_from_lines_names_the_bad_line() {
        let v = risk_tiers_from_lines("", " src/store/\r\n\r\nsrc/store/**\n", "./docs/**", "low")
            .unwrap();
        assert_eq!(
            v,
            json!({"high": ["src/store/**"], "low": ["docs/**"], "default": "low"})
        );
        let (_, stored) = check(SettingScope::User, "delivery.auto_merge_tiers", &v).unwrap();
        assert_eq!(
            stored, v,
            "what the editor builds is what the setting stores"
        );
        let err = risk_tiers_from_lines("", "a/**\n\n src/[ ", "", "high").unwrap_err();
        assert!(
            err.starts_with("High-risk line 3: invalid glob \"src/[\": not a valid glob"),
            "{err}"
        );
        let err = risk_tiers_from_lines("", "", "docs/**\n../x", "high").unwrap_err();
        assert!(
            err.starts_with("Low-risk line 2: invalid glob \"../x\""),
            "{err}"
        );
        assert!(risk_tiers_from_lines("", "", "", "medium").is_err());
        let many: String = (0..=MAX_TIER_GLOBS).map(|i| format!("d{i}/**\n")).collect();
        assert!(
            risk_tiers_from_lines("", &many, "", "high")
                .unwrap_err()
                .contains("at most 200 globs")
        );
    }

    #[test]
    fn auto_merge_tiers_presets_field() {
        let key = "delivery.auto_merge_tiers";
        let (_, v) = check(
            SettingScope::User,
            key,
            &json!({"presets": [" rust", "custom:mine", "local.acme", "rust"], "high": [], "low": [],
                    "default": "high"}),
        )
        .unwrap();
        assert_eq!(v["presets"], json!(["rust", "custom:mine", "local.acme"]));
        // An empty list is kept out, so the value reads as before.
        let (_, v) = check(
            SettingScope::User,
            key,
            &json!({"presets": [], "high": [], "low": [], "default": "high"}),
        )
        .unwrap();
        assert!(v.get("presets").is_none());
        for bad in [
            json!("rust"),
            json!(["Rust"]),
            json!(["custom:"]),
            json!(["a b"]),
        ] {
            let v = json!({"presets": bad, "high": [], "low": [], "default": "high"});
            assert!(check(SettingScope::User, key, &v).is_err(), "{bad}");
        }
        let many: Vec<String> = (0..=MAX_TIER_PRESETS).map(|i| format!("p{i}")).collect();
        let v = json!({"presets": many, "high": [], "low": [], "default": "high"});
        assert!(check(SettingScope::User, key, &v).is_err());
        // The list editor's presets field: commas or spaces.
        let v = risk_tiers_from_lines("rust, docs custom:x local.acme", "", "", "high").unwrap();
        assert_eq!(
            v["presets"],
            json!(["rust", "docs", "custom:x", "local.acme"])
        );
        assert!(risk_tiers_from_lines("Rust!", "", "", "high").is_err());
    }

    #[test]
    fn planning_models_lines_and_resolver() {
        let v = planning_models_from_lines("codex = gpt-x\r\n\n claude-code=best ").unwrap();
        assert_eq!(v, json!({"codex": "gpt-x", "claude-code": "best"}));
        assert_eq!(planning_models_from_lines("").unwrap(), json!({}));
        for (text, want) in [
            (
                "codex = a\n\nemacs = b",
                "line 3: unknown harness \"emacs\"",
            ),
            ("codex a", "line 1: write harness = model"),
            ("codex = ", "line 1: codex has no model"),
            ("codex = a\ncodex = b", "line 2: codex is given twice"),
            ("codex = a b", "one word"),
        ] {
            let err = planning_models_from_lines(text).unwrap_err();
            assert!(err.contains(want), "{err}");
        }
        let spec = spec("work.planning_model").unwrap();
        assert!(spec.validate(&json!({"vim": "x"})).is_err());
        assert!(spec.validate(&json!("x")).is_err());
        let d = Effective::defaults();
        assert_eq!(
            d.planning_model("claude-code", &[]).as_deref(),
            Some("fable")
        );
        assert_eq!(d.planning_model("codex", &[]), None);
        assert_eq!(d.planning_model("nonesuch", &[]), None);
        let m = |id: &str, is_default| crate::store::ReportedModel {
            id: id.into(),
            display_name: String::new(),
            resolved: None,
            is_default,
        };
        // Claude Code: the highest line reported, whatever its `default` is.
        let claude = [m("default", true), m("opus", false), m("sonnet", false)];
        assert_eq!(
            d.planning_model("claude-code", &claude).as_deref(),
            Some("opus")
        );
        let claude = [m("sonnet", false), m("fable", false), m("mythos", false)];
        assert_eq!(
            d.planning_model("claude-code", &claude).as_deref(),
            Some("mythos")
        );
        // Codex: the app-server's default.
        let codex = [m("gpt-a", false), m("gpt-b", true)];
        assert_eq!(d.planning_model("codex", &codex).as_deref(), Some("gpt-b"));
    }

    #[test]
    fn label_policy_from_lines_names_the_bad_line() {
        let v =
            label_policy_from_lines("live", "feature = type: feature\r\n\n agent=bot ").unwrap();
        assert_eq!(
            v,
            json!({"mode": "live", "names": {"feature": "type: feature", "agent": "bot"}})
        );
        assert_eq!(
            label_policy_from_lines("shadow", "").unwrap(),
            json!({"mode": "shadow", "names": {}})
        );
        for (names, want) in [
            (
                "bug = Bug\n\nfeat = Feature",
                "line 3: unknown label key \"feat\"",
            ),
            ("bug Bug", "line 1: write key = Name"),
            ("bug = ", "line 1: bug has no name"),
            ("bug = A\nbug = B", "line 2: bug is named twice"),
        ] {
            let err = label_policy_from_lines("shadow", names).unwrap_err();
            assert!(err.contains(want), "{err}");
        }
        assert!(label_policy_from_lines("on", "").is_err());
    }

    #[test]
    fn risk_presets_from_fields_skips_blank_names_and_names_bad_lines() {
        let group = |name, high| PresetFields {
            name,
            description: " Ours ",
            default: "low",
            high,
            low: "docs/",
        };
        let v = risk_presets_from_fields(&[group("mine", "db/**"), group(" ", "../x")]).unwrap();
        assert_eq!(
            v,
            json!({"mine": {"description": "Ours", "high": ["db/**"], "low": ["docs/**"],
                            "default": "low"}})
        );
        let err = risk_presets_from_fields(&[group("mine", "a/**\n\nsrc/[")]).unwrap_err();
        assert!(
            err.starts_with("Preset mine high-risk line 3: invalid glob"),
            "{err}"
        );
        assert!(risk_presets_from_fields(&[group("Mine!", "")]).is_err());
        assert!(risk_presets_from_fields(&[group("a", ""), group("a", "")]).is_err());
    }

    #[test]
    fn auto_merge_presets_setting() {
        let key = "delivery.auto_merge_presets";
        assert_eq!(spec(key).unwrap().default_value(), json!({}));
        // Owner-level only.
        assert!(check(SettingScope::Project(ProjectId::new()), key, &json!({})).is_err());
        let (_, v) = check(
            SettingScope::User,
            key,
            &json!({"mine": {"description": " Ours ", "high": ["./db/"], "low": ["docs/**"],
                             "default": "low"}}),
        )
        .unwrap();
        assert_eq!(
            v,
            json!({"mine": {"description": "Ours", "high": ["db/**"], "low": ["docs/**"],
                            "default": "low"}})
        );
        for bad in [
            json!({"Mine": {"description": "", "high": [], "low": [], "default": "low"}}),
            json!({"mine": {"high": [], "low": [], "default": "low"}}),
            json!({"mine": {"description": "", "high": ["../x"], "low": [], "default": "low"}}),
            json!({"mine": {"description": "", "high": [], "low": [], "default": "mid"}}),
            json!({"mine": {"description": "a\nb", "high": [], "low": [], "default": "low"}}),
            json!({"mine": {"description": "", "high": [], "low": [], "default": "low",
                            "presets": ["rust"]}}),
        ] {
            assert!(check(SettingScope::User, key, &bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn schedules_setting_fills_defaults_and_refuses_bad_schedules() {
        let key = "work.schedules";
        assert_eq!(spec(key).unwrap().default_value(), json!({}));
        assert!(spec(key).unwrap().enforced);
        let project = SettingScope::Project(ProjectId::new());
        let (_, v) = check(
            project,
            key,
            &json!({"triage": {"title": " Triage issues ", "when": " daily  09:00 "},
                    "bump": {"title": "Bump deps", "body": "Run cargo update", "when":
                             "0 6 * * MON", "if_open": "stack", "start_now": true,
                             "priority": "high"}}),
        )
        .unwrap();
        assert_eq!(
            v,
            json!({"triage": {"title": "Triage issues", "body": "", "when": "daily 09:00",
                              "if_open": "skip", "start_now": false, "priority": "normal"},
                   "bump": {"title": "Bump deps", "body": "Run cargo update",
                            "when": "0 6 * * MON", "if_open": "stack", "start_now": true,
                            "priority": "high"}})
        );
        for (bad, why) in [
            (json!([]), "must be an object"),
            (
                json!({"Triage": {"title": "t", "when": "daily 09:00"}}),
                "not a schedule name",
            ),
            (
                json!({"t": {"when": "daily 09:00"}}),
                "title must be one line",
            ),
            (json!({"t": {"title": "t"}}), "when must be a preset"),
            (
                json!({"t": {"title": "t", "when": "61 * * * *"}}),
                "minute field",
            ),
            (
                json!({"t": {"title": "t", "when": "daily 09:00", "if_open": "queue"}}),
                "if_open",
            ),
            (
                json!({"t": {"title": "t", "when": "daily 09:00", "start_now": "yes"}}),
                "start_now",
            ),
            (
                json!({"t": {"title": "t", "when": "daily 09:00", "priority": "p1"}}),
                "priority",
            ),
            (
                json!({"t": {"title": "t", "when": "daily 09:00", "at": "x"}}),
                "unknown field",
            ),
        ] {
            let err = check(project, key, &bad).unwrap_err().to_string();
            assert!(err.contains(why), "{bad}: {err}");
        }
        let eff = Effective {
            entries: vec![EffectiveSetting {
                spec: spec(key).unwrap(),
                value: v,
                source: Source::Project,
                user: None,
                project: None,
                workspace: None,
                repo: None,
                locked: false,
                commit: None,
            }],
            local_presets: json!({}),
        };
        let read = eff.schedules();
        assert_eq!(read.len(), 2);
        let bump = read.iter().find(|s| s.name == "bump").unwrap();
        assert!(bump.stack && bump.start_now);
        assert_eq!(bump.priority, crate::domain::Priority::High);
        assert_eq!(
            bump.when,
            crate::schedule::When::parse("0 6 * * 1").unwrap()
        );
    }

    #[test]
    fn triggers_setting_fills_defaults_and_refuses_bad_rules() {
        let key = "work.triggers";
        assert_eq!(spec(key).unwrap().default_value(), json!({}));
        let project = SettingScope::Project(ProjectId::new());
        let (_, v) = check(
            project,
            key,
            &json!({"bugs": {"on": "webhook", "title": " Bug report ", "key": "/issue/id",
                             "where": {"/action": "opened"},
                             "contains": {"/issue/labels": "bug"},
                             "pick": ["/issue/title"], "priority": "high"},
                    "red": {"on": "ci_failed"}}),
        )
        .unwrap();
        assert_eq!(
            v,
            json!({"bugs": {"on": "webhook", "title": "Bug report", "body": "",
                            "priority": "high", "key": "/issue/id",
                            "where": {"/action": "opened"},
                            "contains": {"/issue/labels": "bug"}, "pick": ["/issue/title"]},
                   "red": {"on": "ci_failed", "body": "", "priority": "normal"}})
        );
        let too_many: Map<String, Value> = (0..=MAX_TRIGGERS)
            .map(|i| (format!("t{i}"), json!({"on": "ci_failed"})))
            .collect();
        for (bad, why) in [
            (json!([]), "must be an object"),
            (Value::Object(too_many), "at most 20"),
            (
                json!({"T": {"on": "webhook", "title": "t"}}),
                "not a trigger name",
            ),
            (json!({"t": {"title": "t"}}), "on must be one of"),
            (
                json!({"t": {"on": "cron", "title": "t"}}),
                "on must be one of",
            ),
            (json!({"t": {"on": "webhook"}}), "title must be one line"),
            (
                json!({"t": {"on": "webhook", "title": "t", "priority": "urgent"}}),
                "priority",
            ),
            (
                json!({"t": {"on": "webhook", "title": "t", "key": "issue/id"}}),
                "key must be a JSON pointer",
            ),
            (
                json!({"t": {"on": "webhook", "title": "t", "where": {"x": 1}}}),
                "where must be a JSON pointer",
            ),
            (
                json!({"t": {"on": "webhook", "title": "t", "contains": {"/x": 1}}}),
                "contains /x must be one line",
            ),
            (
                json!({"t": {"on": "webhook", "title": "t", "pick": "/x"}}),
                "pick must be a list",
            ),
            (
                json!({"t": {"on": "ci_failed", "key": "/x"}}),
                "unknown field",
            ),
            (
                json!({"t": {"on": "webhook", "title": "t", "when": "x"}}),
                "unknown field",
            ),
        ] {
            let err = check(project, key, &bad).unwrap_err().to_string();
            assert!(err.contains(why), "{bad}: {err}");
        }
        let eff = Effective {
            entries: vec![EffectiveSetting {
                spec: spec(key).unwrap(),
                value: v,
                source: Source::Project,
                user: None,
                project: None,
                workspace: None,
                repo: None,
                locked: false,
                commit: None,
            }],
            local_presets: json!({}),
        };
        let read = eff.triggers();
        assert_eq!(
            read.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["bugs", "red"]
        );
        let bugs = &read[0];
        assert_eq!(bugs.key.as_deref(), Some("/issue/id"));
        assert_eq!(bugs.r#where, vec![("/action".into(), json!("opened"))]);
        assert_eq!(bugs.contains, vec![("/issue/labels".into(), "bug".into())]);
        assert_eq!(bugs.pick, vec!["/issue/title".to_string()]);
        assert_eq!(bugs.priority, crate::domain::Priority::High);
        assert_eq!(read[1].on, "ci_failed");
    }

    #[test]
    fn project_pr_label_policy_defaults_to_shadow_and_accepts_names() {
        let project = SettingScope::Project(ProjectId::new());
        let spec = spec("delivery.pr_labels").unwrap();
        assert_eq!(spec.default_value(), json!({"mode": "shadow", "names": {}}));
        assert_eq!(
            spec.validate(&json!({"mode": "live", "names": {"feature": "type: feature"}}))
                .unwrap(),
            json!({"mode": "live", "names": {"feature": "type: feature"}})
        );
        assert!(
            check(
                project,
                "delivery.pr_labels",
                &json!({"mode": "live", "names": {"feature": "feature", "bug": "FEATURE"}})
            )
            .is_err()
        );
        assert!(
            check(
                project,
                "delivery.pr_labels",
                &json!({"mode": "yes", "names": {}})
            )
            .is_err()
        );
        assert!(!Effective::defaults().pr_labels_live());
        let live = [row(
            "delivery.pr_labels",
            json!({"mode": "live", "names": {}}),
        )];
        assert!(Effective::resolve(&[], Some(&live)).pr_labels_live());
    }

    #[test]
    fn auto_merge_tiers_setting() {
        let project = SettingScope::Project(ProjectId::new());
        let key = "delivery.auto_merge_tiers";
        let d = spec(key).unwrap().default_value();
        assert_eq!(d["default"], json!("high"));
        assert_eq!(d["low"], json!([]));
        assert!(
            d["high"]
                .as_array()
                .unwrap()
                .contains(&json!("src/store/**"))
        );
        // Good: normalised (`./`, a trailing `/`), duplicates dropped, order kept.
        let (_, v) = check(
            project,
            key,
            &json!({"high": ["./src/store/", "Cargo.toml", "src/store/**"],
                    "low": ["docs/**", "*.md"], "default": "low"}),
        )
        .unwrap();
        assert_eq!(
            v,
            json!({"high": ["src/store/**", "Cargo.toml"], "low": ["docs/**", "*.md"],
                   "default": "low"})
        );
        assert!(
            check(
                SettingScope::User,
                key,
                &json!({"high": [], "low": [], "default": "high"})
            )
            .is_ok()
        );
        // Bad shapes, each with its reason.
        let why = |v: Value| match check(project, key, &v) {
            Err(SettingError::Invalid { why, .. }) => why,
            other => panic!("{v} was not refused: {other:?}"),
        };
        assert!(why(json!("src/**")).contains("must be an object"));
        assert!(why(json!({"high": [], "low": []})).contains("missing the field \"default\""));
        assert!(
            why(json!({"high": [], "low": [], "default": "high", "medium": []}))
                .contains("unknown field \"medium\"")
        );
        assert!(
            why(json!({"high": "src/**", "low": [], "default": "high"}))
                .contains("high must be a list")
        );
        assert!(
            why(json!({"high": [], "low": [3], "default": "high"}))
                .contains("low must hold only glob strings")
        );
        assert!(
            why(json!({"high": [], "low": [], "default": "medium"}))
                .contains("default must be one of high, low")
        );
        // A bad glob: unbalanced, absolute, `..`, empty.
        for bad in ["src/[ab", "/etc/**", "../x", "", "src/a b"] {
            let w = why(json!({"high": [bad], "low": [], "default": "high"}));
            assert!(w.starts_with("high has a bad glob"), "{bad}: {w}");
        }
        // At most 200 globs per list.
        let many: Vec<String> = (0..=MAX_TIER_GLOBS).map(|i| format!("d{i}/**")).collect();
        assert!(
            why(json!({"high": [], "low": many, "default": "low"})).contains("at most 200 globs")
        );
        let enough = &many[..MAX_TIER_GLOBS];
        assert!(
            check(
                project,
                key,
                &json!({"high": enough, "low": [], "default": "low"})
            )
            .is_ok()
        );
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
        assert_eq!(d.stall_release_hours(), 24);
        assert_eq!(d.fruitless_release_limit(), 3);
        assert_eq!(
            Effective::resolve(&[row("work.fruitless_release_limit", json!(0))], None)
                .fruitless_release_limit(),
            0
        );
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
        range("work.autonomy_reminder_minutes", 1, 240);
        range("work.autonomy_busy_minutes", 1, 240);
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
            "work.autonomy_reminder_minutes",
            "work.autonomy_busy_minutes",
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
            "work.autonomy_reminder_minutes",
            "work.autonomy_busy_minutes",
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
    fn plan_auto_settings_accept_only_the_supported_modes() {
        let key = "work.plan_auto_approve";
        let setting = spec(key).expect("plan auto-approval setting is registered");
        assert_eq!(setting.default_value(), json!("off"));
        assert!(setting.per_project);
        assert!(setting.enforced);
        assert!(setting.gated);
        assert!(setting.from_file);

        for mode in ["off", "immediate", "5m", "15m", "1h"] {
            assert!(
                check(SettingScope::User, key, &json!(mode)).is_ok(),
                "{mode}"
            );
        }
        for mode in ["30m", "on", "OFF", "0", "2h"] {
            assert!(
                check(SettingScope::User, key, &json!(mode)).is_err(),
                "{mode}"
            );
        }

        for (mode, delay) in [
            ("off", None),
            ("immediate", Some(0)),
            ("5m", Some(5 * 60)),
            ("15m", Some(15 * 60)),
            ("1h", Some(60 * 60)),
        ] {
            let rows = [StoredSetting {
                key: key.into(),
                value: json!(mode),
                updated_at: OffsetDateTime::UNIX_EPOCH,
                updated_by: "human".into(),
            }];
            let policy = Effective::resolve(&rows, None).plan_auto_policy();
            assert_eq!(policy.mode, mode);
            assert_eq!(policy.delay_seconds(), delay, "{mode}");
        }
    }

    #[test]
    fn plan_low_holds_normalised_globs() {
        let key = "work.plan_low";
        let setting = spec(key).expect("plan_low is registered");
        assert_eq!(setting.default_value(), json!([]));
        assert!(setting.per_project && setting.gated && setting.from_file);
        assert_eq!(
            check(
                SettingScope::User,
                key,
                &json!(["docs/**", "docs/**", "README.md"])
            )
            .unwrap()
            .1,
            json!(["docs/**", "README.md"])
        );
        assert!(check(SettingScope::User, key, &json!(["../x"])).is_err());
        assert!(check(SettingScope::User, key, &json!("docs/**")).is_err());
        assert_eq!(
            globs_from_lines("docs/**\n\n  README.md \n").unwrap(),
            json!(["docs/**", "README.md"])
        );
        let rows = [StoredSetting {
            key: key.into(),
            value: json!(["docs/**"]),
            updated_at: OffsetDateTime::UNIX_EPOCH,
            updated_by: "human".into(),
        }];
        assert_eq!(Effective::resolve(&rows, None).plan_low(), vec!["docs/**"]);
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
                reminder_minutes: 15,
                busy_minutes: 15,
                limit_percent: 80,
                daily_budget_usd: 20,
            }
        );
        assert_eq!(d.autonomy_budget_all_usd(), None);
        let user = [
            row("work.autonomy", json!("chain")),
            row("work.autonomy_idle_minutes", json!(30)),
            row("work.autonomy_max_nudges", json!(5)),
            row("work.autonomy_reminder_minutes", json!(20)),
            row("work.autonomy_busy_minutes", json!(25)),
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
                reminder_minutes: 20,
                busy_minutes: 25,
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
    fn engine_rules_validation() {
        let spec = spec("delivery.engine_rules").unwrap();
        assert_eq!(spec.default_value(), json!({}));
        assert_eq!(
            spec.validate(&json!({"ci_note": "engine", "acme.ping": "shadow"}))
                .unwrap(),
            json!({"ci_note": "engine", "acme.ping": "shadow"})
        );
        assert!(spec.validate(&json!({"ci_note": "maybe"})).is_err());
        assert!(spec.validate(&json!({"CI note": "engine"})).is_err());
        assert!(spec.validate(&json!({"": "engine"})).is_err());
        assert!(spec.validate(&json!(["ci_note"])).is_err());
        let many: Map<String, Value> = (0..=MAX_ENGINE_RULES)
            .map(|i| (format!("r{i}"), json!("engine")))
            .collect();
        assert!(spec.validate(&Value::Object(many)).is_err());
        let e = Effective::resolve(
            &[row("delivery.engine_rules", json!({"ci_note": "engine"}))],
            Some(&[row(
                "delivery.engine_rules",
                json!({"review_round": "engine"}),
            )]),
        );
        // A project's map replaces the defaults' map as a whole.
        assert_eq!(
            e.engine_rules().into_iter().collect::<Vec<_>>(),
            vec![("review_round".to_string(), "engine".to_string())]
        );
    }

    fn layer(commit: &str, settings: Value, lock: &[&str]) -> FileLayer {
        FileLayer {
            commit: commit.into(),
            settings: settings.as_object().unwrap().clone(),
            lock: lock.iter().map(|k| (*k).to_string()).collect(),
            local_presets: json!({}),
        }
    }

    const KEY: &str = "review.max_rounds";

    /// Each layer that sets `review.max_rounds` (1 workspace, 2 user, 3 repo, 4 project), as
    /// the value it sets.
    fn resolve_set(set: &[u8], lock: &[&str]) -> EffectiveSetting {
        let has = |n: u8| set.contains(&n);
        let files = FileLayers {
            workspace: Some(layer(
                "aaaaaaaaaa",
                if has(1) { json!({KEY: 1}) } else { json!({}) },
                lock,
            )),
            repo: Some(layer(
                "bbbbbbbbbb",
                if has(3) { json!({KEY: 3}) } else { json!({}) },
                &[],
            )),
        };
        let user: Vec<_> = has(2).then(|| row(KEY, json!(2))).into_iter().collect();
        let project: Vec<_> = has(4).then(|| row(KEY, json!(4))).into_iter().collect();
        Effective::resolve_layers(&user, Some(&project), &files)
            .get(KEY)
            .unwrap()
            .clone()
    }

    #[test]
    fn every_pair_of_layers_resolves_in_order() {
        let source = [
            Source::WorkspaceRepo,
            Source::User,
            Source::RepoFile,
            Source::Project,
        ];
        for lo in 1..=4u8 {
            for hi in lo + 1..=4 {
                let e = resolve_set(&[lo, hi], &[]);
                assert_eq!(e.value, json!(hi), "layers {lo} and {hi}");
                assert_eq!(
                    e.source,
                    source[usize::from(hi - 1)],
                    "layers {lo} and {hi}"
                );
                assert!(!e.locked);
            }
        }
        let e = resolve_set(&[], &[]);
        assert_eq!((e.source, e.commit), (Source::Default, None));
        let e = resolve_set(&[1, 2, 3], &[]);
        assert_eq!(e.source_label(), "repo_file@bbbbbbb");
        assert_eq!(
            (e.workspace, e.user, e.repo, e.project),
            (Some(json!(1)), Some(json!(2)), Some(json!(3)), None)
        );
        assert_eq!(
            resolve_set(&[1], &[]).source_label(),
            "workspace_repo@aaaaaaa"
        );
        // The two-layer form is the layered one with no files.
        let rows = [row(KEY, json!(2))];
        assert_eq!(
            Effective::resolve(&rows, None).get(KEY).unwrap().value,
            Effective::resolve_layers(&rows, None, &FileLayers::default())
                .get(KEY)
                .unwrap()
                .value
        );
    }

    #[test]
    fn a_lock_beats_the_owner_the_repo_and_the_project() {
        let e = resolve_set(&[1, 2, 3, 4], &[KEY]);
        assert_eq!(
            (e.value, e.source, e.locked),
            (json!(1), Source::WorkspaceRepo, true)
        );
        assert_eq!(e.project, Some(json!(4)), "the row is kept, only outranked");
        // A lock without a value locks the built-in default.
        let e = resolve_set(&[2, 3, 4], &[KEY]);
        assert_eq!(e.value, spec(KEY).unwrap().default_value());
        assert_eq!((e.source, e.locked), (Source::Default, true));
        // Other keys are untouched.
        let files = FileLayers {
            workspace: Some(layer("c", json!({}), &[KEY])),
            repo: None,
        };
        let e = Effective::resolve_layers(&[row("review.local_rounds", json!(2))], None, &files);
        assert!(!e.get("review.local_rounds").unwrap().locked);
        assert_eq!(e.get("review.local_rounds").unwrap().value, json!(2));
    }

    #[test]
    fn a_repo_value_for_a_workspace_only_key_is_dropped() {
        let spec = KEYS
            .iter()
            .find(|s| !s.per_project && s.from_file && matches!(s.kind, Kind::Int { .. }))
            .unwrap();
        let Kind::Int { min, .. } = spec.kind else {
            unreachable!()
        };
        let files = FileLayers {
            workspace: None,
            repo: Some(layer("r", json!({spec.key: min}), &[])),
        };
        let e = Effective::resolve_layers(&[], Some(&[]), &files);
        let e = e.get(spec.key).unwrap();
        assert_eq!((e.source, e.repo.clone()), (Source::Default, None));
        // A file never sets a key no file may set, even if a snapshot holds it.
        let files = FileLayers {
            workspace: Some(layer("w", json!({"ui.theme": "dark"}), &["ui.theme"])),
            repo: None,
        };
        let e = Effective::resolve_layers(&[], None, &files);
        let theme = e.get("ui.theme").unwrap();
        assert_eq!((theme.source, theme.locked), (Source::Default, false));
    }

    #[test]
    fn no_registered_key_is_a_dotted_prefix_of_another() {
        for a in &KEYS {
            for b in &KEYS {
                assert!(
                    !b.key.starts_with(&format!("{}.", a.key)),
                    "{} is a prefix of {}",
                    a.key,
                    b.key
                );
            }
        }
    }

    /// Changing a count here means a new key was classified: gated (a file change waits for
    /// the owner), never from a file, or applied as soon as it merges. Decide it on purpose
    /// and update `docs/configuration.md`.
    #[test]
    fn the_official_marketplace_needs_a_valid_repo() {
        let with = |repo: &str| {
            let rows = [StoredSetting {
                key: "registry.official_repo".into(),
                value: json!(repo),
                updated_at: OffsetDateTime::UNIX_EPOCH,
                updated_by: "human".into(),
            }];
            Effective::resolve(&rows, None).official_marketplace()
        };
        assert_eq!(with("acme/market.v2").as_deref(), Some("acme/market.v2"));
        for bad in ["../x", "acme/..", "acme", "acme/x/y", "acme/a b", "/x"] {
            assert_eq!(with(bad), None, "{bad}");
        }
    }

    #[test]
    fn checklist_items_are_validated() {
        let spec = spec("delivery.pr_checklist_items").unwrap();
        assert_eq!(spec.validate(&json!([])).unwrap(), json!([]));
        assert_eq!(
            spec.validate(&json!([{"id": "qa", "text": " QA signed off "}]))
                .unwrap(),
            json!([{"id": "qa", "text": "QA signed off", "reset_on_push": false}])
        );
        let bad = |v: Value| spec.validate(&v).unwrap_err();
        assert!(
            bad(json!([{"id": "qa", "text": "a"}, {"id": "qa", "text": "b"}])).contains("twice")
        );
        assert!(bad(json!([{"id": "Q A", "text": "a"}])).contains("lowercase"));
        let many: Vec<Value> = (0..21)
            .map(|i| json!({"id": format!("i{i}"), "text": "t"}))
            .collect();
        assert!(bad(Value::Array(many)).contains("at most 20"));
        assert!(bad(json!([{"id": "qa", "text": "x".repeat(121)}])).contains("120"));
        assert!(bad(json!([{"id": "qa", "text": "t", "color": "red"}])).contains("unknown field"));
    }

    #[test]
    fn checklist_item_check_names_an_extension() {
        let spec = spec("delivery.pr_checklist_items").unwrap();
        assert_eq!(
            spec.validate(&json!([{"id": "qa", "text": "QA", "check": "extension:acme.qa_1-x"}]))
                .unwrap(),
            json!([{"id": "qa", "text": "QA", "reset_on_push": false, "check": "extension:acme.qa_1-x"}])
        );
        let bad = |v: Value| spec.validate(&v).unwrap_err();
        let long = format!("extension:{}", "a".repeat(65));
        for check in [
            json!("extension:"),
            json!("extension:Q A"),
            json!("ci"),
            json!(long),
            json!(true),
        ] {
            let item = json!([{"id": "qa", "text": "t", "check": check}]);
            assert!(bad(item).contains("check must be"), "{check}");
        }
        assert!(
            bad(json!([{"id": "qa", "text": "t", "check": "extension:ci", "reset_on_push": true}]))
                .contains("reset_on_push")
        );
        let ok = format!("extension:{}", "a".repeat(64));
        assert!(
            spec.validate(&json!([{"id": "qa", "text": "t", "check": ok}]))
                .is_ok()
        );
    }

    #[test]
    fn every_key_is_classified_for_files() {
        let gated = KEYS.iter().filter(|s| s.gated).count();
        let never = KEYS.iter().filter(|s| !s.from_file).count();
        let plain = KEYS.iter().filter(|s| s.from_file && !s.gated).count();
        assert_eq!((gated, never, plain), (42, 8, 49));
        assert!(KEYS.iter().all(|s| s.from_file || !s.gated));
        for key in [
            "delivery.auto_merge_paused",
            "ui.theme",
            "knowledge.embeddings_endpoint",
        ] {
            assert!(!spec(key).unwrap().from_file, "{key}");
        }
    }

    #[test]
    fn config_files_read_dotted_quoted_and_nested_keys() {
        let text = r#"
version = 1
lock = ["review.blocking_severity", "source:obra/superpowers"]

[settings]
review.max_rounds = 3
"review.local_rounds" = 2
review.blocking_severity = "P2"
delivery.auto_merge_tiers = { high = ["migrations/**"], low = [], default = "low" }

[settings.work]
require_plan_default = true

[[registry]]
repo = "acme/axle-registry"
rev = "0123456789abcdef0123456789abcdef01234567"
"#;
        let p = parse_config(ConfigFile::Workspace, text).unwrap();
        assert_eq!(p.settings["review.max_rounds"], json!(3));
        assert_eq!(p.settings["review.local_rounds"], json!(2));
        assert_eq!(p.settings["work.require_plan_default"], json!(true));
        assert_eq!(
            p.settings["delivery.auto_merge_tiers"],
            spec("delivery.auto_merge_tiers")
                .unwrap()
                .validate(&json!({"high": ["migrations/**"], "low": [], "default": "low"}))
                .unwrap()
        );
        assert_eq!(
            p.lock,
            vec!["review.blocking_severity", "source:obra/superpowers"]
        );
    }

    #[test]
    fn a_bad_config_file_is_refused_whole() {
        let refused = |file: ConfigFile, text: &str, why: &str| {
            let errors = parse_config(file, text).unwrap_err();
            assert!(
                errors.iter().any(|e| e.contains(why)),
                "{text:?}: {errors:?} has no {why:?}"
            );
        };
        let ws = ConfigFile::Workspace;
        refused(ws, "version = 1\n[settings\n", "");
        refused(
            ws,
            "[settings]\nreview.max_rounds = 3\n",
            "version is missing",
        );
        refused(ws, "version = 2\n", "not supported");
        refused(
            ws,
            "version = 1\n[settings]\nreview.nope = 1\n",
            "unknown setting \"review.nope\"",
        );
        refused(
            ws,
            "version = 1\n[settings]\nreview.max_rounds = \"x\"\n",
            "review.max_rounds must",
        );
        refused(
            ws,
            "version = 1\n[settings]\nui.theme = \"dark\"\n",
            "never be set from a file",
        );
        refused(
            ws,
            "version = 1\nlock = [\"delivery.auto_merge_paused\"]\n",
            "never be set or locked",
        );
        refused(
            ws,
            "version = 1\nlock = [\"work.autonomy\"]\n",
            "kill switch",
        );
        refused(ws, "version = 1\nlock = [\"nope\"]\n", "unknown setting");
        refused(
            ws,
            "version = 1\n[settings]\nreview.max_rounds = 3\n\"review.max_rounds\" = 2\n",
            "set twice",
        );
        refused(ws, "version = 1\nbogus = 1\n", "may not hold \"bogus\"");
        refused(
            ws,
            &format!("version = 1\n#{}\n", "x".repeat(MAX_CONFIG_FILE)),
            "KiB",
        );
        let repo = ConfigFile::Repo;
        refused(
            repo,
            "version = 1\nlock = [\"review.max_rounds\"]\n",
            "may not hold \"lock\"",
        );
        // A registry entry, allowed in either file, must pin a full revision.
        refused(
            repo,
            "version = 1\n[[registry]]\nrepo = \"a/b\"\n",
            "a full pinned rev",
        );
        assert!(
            parse_config(
                repo,
                "version = 1\n[[registry]]\nrepo = \"a/b\"\nrev = \"0123456789abcdef0123456789abcdef01234567\"\n"
            )
            .is_ok()
        );
        let workspace_only = KEYS
            .iter()
            .find(|s| !s.per_project && s.from_file && matches!(s.kind, Kind::Int { .. }))
            .unwrap();
        let Kind::Int { min, .. } = workspace_only.kind else {
            unreachable!()
        };
        refused(
            repo,
            &format!("version = 1\n[settings]\n{} = {min}\n", workspace_only.key),
            "whole workspace only",
        );
        // The same key is fine in the workspace file.
        assert!(
            parse_config(
                ws,
                &format!("version = 1\n[settings]\n{} = {min}\n", workspace_only.key)
            )
            .is_ok()
        );
    }

    /// `auto` resolves by the project key; explicit values and the text keys apply as set.
    #[test]
    fn delivery_keys_resolve_by_project_key() {
        let at = time::macros::datetime!(2027-01-01 0:00 UTC);
        let project = |key: &str| crate::domain::Project {
            id: ProjectId::new(),
            key: key.into(),
            display_name: key.into(),
            created_at: at,
            local_host: None,
            adopt_key: None,
            source: crate::domain::ProjectSource::AgentCheckout,
            hidden_at: None,
            app_visible: None,
        };
        let (gh, local) = (project("github.com/acme/web"), project("local/mac/notes"));
        let defaults = Effective::defaults();
        let d = defaults.delivery(&gh.key, ProjectDelivery::defaults(&gh, at));
        assert_eq!(d, ProjectDelivery::defaults(&gh, at));
        let d = defaults.delivery(&local.key, ProjectDelivery::defaults(&local, at));
        assert_eq!(d.release_source, ReleaseSource::Generic);
        assert_eq!(d.deploy_source, DeploySource::Generic);

        let user = [
            row("delivery.stages", json!(["deployed", "in_pr", "in_pr"])),
            row("delivery.release_source", json!("github_tags")),
            row("delivery.tag_pattern", json!("v*")),
            row("delivery.deploy_source", json!("none")),
            row("delivery.required_environment", json!("prod")),
        ];
        let e = Effective::resolve(&user, None);
        let d = e.delivery(&gh.key, ProjectDelivery::defaults(&gh, at));
        assert_eq!(d.stages, [DeliveryStage::InPr, DeliveryStage::Deployed]);
        assert_eq!(d.release_source, ReleaseSource::GithubTags);
        assert_eq!(d.tag_pattern.as_deref(), Some("v*"));
        assert_eq!(d.deploy_source, DeploySource::None);
        assert_eq!(d.required_environment, "prod");
        // A GitHub source off github.com is what `auto` gives there.
        let d = e.delivery(&local.key, ProjectDelivery::defaults(&local, at));
        assert_eq!(d.release_source, ReleaseSource::Generic);
        assert_eq!(d.deploy_source, DeploySource::None);
    }

    #[test]
    fn delivery_keys_validate_as_the_form() {
        let p = SettingScope::Project(ProjectId::new());
        assert!(check(p, "delivery.stages", &json!(["shipped"])).is_err());
        assert_eq!(
            check(p, "delivery.stages", &json!(["merged", "in_pr"]))
                .unwrap()
                .1,
            json!(["in_pr", "merged"])
        );
        assert!(check(p, "delivery.tag_pattern", &json!("v*x*")).is_err());
        assert_eq!(
            check(p, "delivery.tag_pattern", &json!(" ")).unwrap().1,
            json!("")
        );
        assert!(check(p, "delivery.required_environment", &json!("")).is_err());
        assert!(check(p, "delivery.required_environment", &json!("a b")).is_err());
        assert!(check(p, "delivery.release_source", &json!("github_deployments")).is_err());
        assert!(check(p, "delivery.deploy_source", &json!("auto")).is_ok());
    }
}
