//! Ids and structs shared by every layer.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

macro_rules! id_type {
    ($($(#[$meta:meta])* $name:ident),+ $(,)?) => {$(
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(Uuid);

        impl $name {
            /// A new time-ordered (UUID v7) id.
            pub fn new() -> Self {
                Self(Uuid::now_v7())
            }

            pub fn as_uuid(&self) -> Uuid {
                self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl From<Uuid> for $name {
            fn from(u: Uuid) -> Self {
                Self(u)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }

        impl FromStr for $name {
            type Err = uuid::Error;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Uuid::parse_str(s).map(Self)
            }
        }
    )+};
}

id_type!(
    ProjectId,
    AgentId,
    SessionId,
    TaskId,
    MessageId,
    TokenId,
    EnrollmentId,
    UsageId,
    DelegationId,
    /// A note on the findings board (`store::knowledge`).
    FindingId,
    /// A standing job: a named, long-lived duty in a project (`store::standing_jobs`).
    StandingJobId,
    /// A machine enrolled to run tasks headless (`store::fleet`).
    FleetNodeId,
    /// One fleet run of a task on a node (`store::fleet`).
    FleetRunId,
    /// A tenant boundary: every stored row belongs to one scope, and every store handle
    /// runs in one (see `store::Storage`).
    ScopeId
);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub id: ProjectId,
    /// Normalised key, e.g. `github.com/acme/platform-infra` or `local/<host>/<folder>`.
    /// Changes only when the human adopts a git remote for a local project.
    pub key: String,
    /// Human label shown in the UI (editable).
    pub display_name: String,
    pub created_at: OffsetDateTime,
    /// The host of a local project (one made for a folder without a git remote).
    pub local_host: Option<String>,
    /// The git key this local project's folder now has, waiting for the human to adopt it.
    pub adopt_key: Option<String>,
    /// Where the project came from, computed from its forge links and local folder.
    pub source: ProjectSource,
    /// When the human hid the project from the default project lists.
    pub hidden_at: Option<OffsetDateTime>,
    /// Whether a GitHub App installation can see the project's repository now: `None` when
    /// no installation ever listed it, `Some(false)` when every installation that did has
    /// stopped listing it.
    pub app_visible: Option<bool>,
}

impl Project {
    /// Every App installation that listed the project's repository has stopped listing it.
    pub fn no_longer_visible(&self) -> bool {
        self.app_visible == Some(false)
    }

    /// Whether pickers and the default lists offer the project: it is not hidden, and it is
    /// not a repository no installation can see any more.
    pub fn listed(&self) -> bool {
        self.hidden_at.is_none() && !self.no_longer_visible()
    }

    /// The project as pickers and labels show it: `org › name`, where the org comes from
    /// the key ([`project_org`]): `github.com/acme/axle` named `axle` is `acme › axle`, a
    /// local project `local/mbp/notes` is `mbp › notes`. The name is the (editable) display
    /// name. A key with no org gives the name alone.
    pub fn label(&self) -> String {
        project_label(&self.key, &self.display_name)
    }
}

/// The separator between a project's org and its name in labels.
pub const ORG_SEPARATOR: &str = " › ";

/// The org part of a project key: the owner of a forge key (`github.com/acme/axle` and
/// `github.com/acme/mono/web` are `acme`), the host of a local key (`local/<host>/<folder>`);
/// `None` for a key with fewer than three parts.
pub fn project_org(key: &str) -> Option<&str> {
    let mut parts = key.split('/');
    let _forge = parts.next()?;
    let org = parts.next().filter(|o| !o.is_empty())?;
    parts.next().filter(|n| !n.is_empty())?;
    Some(org)
}

/// `org › name` for a project with `key` and display name `name` (see [`Project::label`]).
/// A name that already starts with the org (`acme/axle`, the default for a checkout's
/// project) drops it: `acme › axle`, not `acme › acme/axle`.
pub fn project_label(key: &str, name: &str) -> String {
    match project_org(key) {
        Some(org) => format!("{org}{ORG_SEPARATOR}{}", label_name(org, name)),
        None => name.to_string(),
    }
}

/// `name` without a leading `org/` (any case), as a label shows it after the org.
pub fn label_name<'a>(org: &str, name: &'a str) -> &'a str {
    let head = name
        .get(..org.len())
        .filter(|h| h.eq_ignore_ascii_case(org));
    match head.and_then(|_| name.get(org.len()..)?.strip_prefix('/')) {
        Some(rest) => rest,
        None => name,
    }
}

/// Where a project came from (computed, never stored): a GitHub App installation listed its
/// repository, it is a folder without a git remote, or an agent's checkout named it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectSource {
    /// Linked to a repository an App installation listed; `account` is the installation's
    /// account login (its external id when the installation row is gone).
    GithubApp { account: String },
    /// A `local/<host>/<folder>` project.
    Local,
    /// Created on an agent's first contact from a git checkout.
    AgentCheckout,
}

impl ProjectSource {
    /// The source of a project with `local_host` and, when it has forge links, `app_account`.
    pub fn of(app_account: Option<String>, local_host: Option<&str>) -> Self {
        match (app_account, local_host) {
            (Some(account), _) => Self::GithubApp { account },
            (None, Some(_)) => Self::Local,
            (None, None) => Self::AgentCheckout,
        }
    }

    /// The source as one word: `github_app`, `local` or `agent_checkout`.
    pub fn word(&self) -> &'static str {
        match self {
            Self::GithubApp { .. } => "github_app",
            Self::Local => "local",
            Self::AgentCheckout => "agent_checkout",
        }
    }

    /// The installation's account login of a `GithubApp` project.
    pub fn account(&self) -> Option<&str> {
        match self {
            Self::GithubApp { account } => Some(account),
            Self::Local | Self::AgentCheckout => None,
        }
    }
}

/// What adopting a local project's git remote did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Adoption {
    /// No project had the git key: the local project now carries it.
    Renamed(Project),
    /// The git key's project existed: everything moved into it (returned).
    Merged(Project),
}

/// Stable identity `(project, host, harness)`; `project_id` is `None` for agents with no
/// home project.
/// Longest project display name the UI accepts, in characters.
pub const DISPLAY_NAME_MAX: usize = 80;

/// A display name set by the human, made safe to show to models and people: trimmed,
/// 1–`DISPLAY_NAME_MAX` characters, with no control characters, no invisible formatting
/// characters (bidi overrides, zero-width marks) and no `[` / `]` (MCP output frames peer
/// content in brackets and prints display names unframed, so they must not fake a frame).
pub fn clean_display_name(raw: &str) -> Result<String, &'static str> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("A display name must not be empty.");
    }
    if name.chars().count() > DISPLAY_NAME_MAX {
        return Err("A display name is at most 80 characters.");
    }
    let invisible = |c: char| matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}');
    if name.chars().any(|c| c.is_control() || invisible(c)) {
        return Err("A display name must not contain control or invisible characters.");
    }
    if name.contains(['[', ']']) {
        return Err("A display name must not contain [ or ].");
    }
    Ok(name.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agent {
    pub id: AgentId,
    pub project_id: Option<ProjectId>,
    pub host: String,
    pub harness: String,
    pub created_at: OffsetDateTime,
}

/// One live harness process of an agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub id: SessionId,
    pub agent_id: AgentId,
    pub token_id: TokenId,
    pub started_at: OffsetDateTime,
    pub last_heartbeat_at: OffsetDateTime,
    pub last_tool_call_at: OffsetDateTime,
    /// What the harness last reported about its turn; `Unknown` until the first report.
    pub turn_state: TurnState,
    pub turn_state_at: Option<OffsetDateTime>,
    /// How Axle can reach this session when it is idle; `None` means it cannot.
    pub wake_channel: WakeChannel,
    /// The task a wake is reserved for, until `wake_until`.
    pub wake_task_id: Option<TaskId>,
    pub wake_until: Option<OffsetDateTime>,
    pub last_woken_at: Option<OffsetDateTime>,
    /// Set on sessions started by a headless run.
    pub run_id: Option<String>,
    /// The digest of the agent instructions it last received (`service::context`).
    pub bundle_rev: Option<String>,
    /// The machine account (`AXL_ACCOUNT`) of its latest limit reading; `None` for the
    /// harness's normal login or before a reading.
    pub account_name: Option<String>,
}

/// A bearer token as listed to the admin (the plaintext is shown once, at creation, and
/// only its SHA-256 hash is stored).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenInfo {
    pub id: TokenId,
    pub label: String,
    pub created_at: OffsetDateTime,
    pub last_used_at: Option<OffsetDateTime>,
    pub revoked_at: Option<OffsetDateTime>,
    /// The token that replaced this one when its machine logged in again (same machine).
    pub replaced_by: Option<TokenId>,
}

/// Generates `as_str` / `FromStr` / `Display` for a fieldless enum stored as text.
/// With `else Variant`, that tuple variant holds a stored string no `$text` matches: `as_str`
/// returns it, `FromStr` still refuses it.
macro_rules! text_enum {
    ($name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        text_enum!(@impl $name { $($variant => $text),+ } {});
    };
    ($name:ident { $($variant:ident => $text:literal),+ $(,)? } else $unknown:ident) => {
        text_enum!(@impl $name { $($variant => $text),+ } { Self::$unknown(s) => s, });
    };
    (@impl $name:ident { $($variant:ident => $text:literal),+ } { $($extra:tt)* }) => {
        impl $name {
            pub fn as_str(&self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)+
                    $($extra)*
                }
            }
        }

        impl FromStr for $name {
            type Err = String;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s {
                    $($text => Ok(Self::$variant),)+
                    other => Err(format!(concat!("unknown ", stringify!($name), " {:?}"), other)),
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

/// A scope: the unit every row and every store handle belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeInfo {
    pub id: ScopeId,
    /// Unique; `default` for the scope a single-scope server runs in.
    pub name: String,
    pub state: ScopeState,
    pub created_at: OffsetDateTime,
}

/// Whether a scope serves requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeState {
    Active,
    /// Resolves nothing: `Storage::scope` returns `None` for it.
    Disabled,
}

text_enum!(ScopeState {
    Active => "active",
    Disabled => "disabled",
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    /// Asked of another project and waiting for the human to approve it; never claimable.
    Requested,
    /// Parked by the human or an agent: never claimable, offered, woken for or queued. Only
    /// the human's Start (or Plan this) in the web UI moves it on.
    Backlog,
    Open,
    /// Claimed, but the owner is writing a plan for the human to approve before any work.
    Planning,
    Claimed,
    Blocked,
    Review,
    /// Finished by its agent, waiting on the world (merge, release, deploy); the column
    /// comes from `delivery_stage`. Only delivery signals and the human move it.
    Delivering,
    Done,
    Cancelled,
}

text_enum!(TaskStatus {
    Requested => "requested",
    Backlog => "backlog",
    Open => "open",
    Planning => "planning",
    Claimed => "claimed",
    Blocked => "blocked",
    Review => "review",
    Delivering => "delivering",
    Done => "done",
    Cancelled => "cancelled",
});

impl TaskStatus {
    /// Every status, in workflow order.
    pub const ALL: [TaskStatus; 10] = [
        Self::Requested,
        Self::Backlog,
        Self::Open,
        Self::Planning,
        Self::Claimed,
        Self::Blocked,
        Self::Review,
        Self::Delivering,
        Self::Done,
        Self::Cancelled,
    ];
}

/// What a session's harness says it is doing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnState {
    #[default]
    Unknown,
    Busy,
    Idle,
}

text_enum!(TurnState {
    Unknown => "unknown",
    Busy => "busy",
    Idle => "idle",
});

/// How Axle reaches an idle session (`None`: it cannot).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum WakeChannel {
    #[default]
    None,
    ClaudeSocket,
    ClaudeMonitor,
    CodexAppServer,
    OpencodeApi,
    /// The Copilot CLI's UI server (harness adapters step 5).
    CopilotUi,
    /// An `axl watch` process the harness runs, reached through the receiver lease.
    Monitor,
    /// A harness gateway RPC, reached through the receiver lease like a monitor.
    Gateway,
    /// A wake channel registered by an embedding application, persisted as `ext:<name>`.
    /// Reads are supported before writes are enabled so older releases can inspect rows
    /// created by a later release.
    Extension,
}

impl WakeChannel {
    /// The persisted and wire representation of this channel.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::ClaudeSocket => "claude-socket",
            Self::ClaudeMonitor => "claude-monitor",
            Self::CodexAppServer => "codex-app-server",
            Self::OpencodeApi => "opencode-api",
            Self::CopilotUi => "copilot-ui",
            Self::Monitor => "monitor",
            Self::Gateway => "gateway",
            Self::Extension => "extension",
        }
    }
}

impl FromStr for WakeChannel {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "none" => Ok(Self::None),
            "claude-socket" => Ok(Self::ClaudeSocket),
            "claude-monitor" => Ok(Self::ClaudeMonitor),
            "codex-app-server" => Ok(Self::CodexAppServer),
            "opencode-api" => Ok(Self::OpencodeApi),
            "copilot-ui" => Ok(Self::CopilotUi),
            "monitor" => Ok(Self::Monitor),
            "gateway" => Ok(Self::Gateway),
            "extension" => Ok(Self::Extension),
            _ if value
                .strip_prefix("ext:")
                .is_some_and(|name| !name.is_empty()) =>
            {
                Ok(Self::Extension)
            }
            _ => Err(format!("unknown WakeChannel {:?}", value)),
        }
    }
}

impl fmt::Display for WakeChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for WakeChannel {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

/// Read any nonempty `ext:` channel as the marker. The heartbeat handler gates writes until
/// a later release, after all supported readers understand the persisted form.
impl<'de> Deserialize<'de> for WakeChannel {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// Whether an attempt woke a live session or started a headless run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeKind {
    Wake,
    Headless,
}

text_enum!(WakeKind {
    Wake => "wake",
    Headless => "headless",
});

/// What caused a wake attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeTrigger {
    HumanPost,
    HumanReply,
    HumanDecision,
    StartNow,
    ChildOfSanctioned,
    RequestApproved,
    AutoStart,
    PeerPost,
    ChildClosed,
    Queue,
    /// GitHub review feedback on the task's PR: a change request or new review comments.
    ReviewActivity,
    /// CI turned failing on the task's PR: sent once per head SHA, with the failing note.
    CiFailing,
    /// A blocked task's open PR became clean: its owner is asked to review the wait.
    BlockedClean,
    /// The task's PR started conflicting with its base: sent once per head SHA and conflict
    /// episode, with the conflict note.
    PrConflict,
    /// The parent of a stacked PR was force-pushed and this task needs to restack.
    Restack,
    /// Autonomy: the owner was idle holding an unfinished task.
    AutonomyResume,
    /// Autonomy: the oldest open task was routed to an idle session holding nothing.
    AutonomyPickup,
    /// Autonomy: the session finished its task, so the next open task was routed to it.
    AutonomyChain,
    /// Axle asks an idle session to write its session handoff (session handoff design).
    HandoffCompose,
    /// Axle starts a fresh session from the handoff it was given at SessionStart.
    HandoffContinue,
    /// The subscription reset arrived for a session stopped by a usage limit.
    LimitResetContinue,
    /// An open, claimable task was created in a project the session's agent works in.
    NewTask,
    /// The human's new (not a reply) direct message to the agent or one of its sessions.
    DirectMessage,
    /// Another agent's direct message (`send_message`) to the agent or one of its sessions.
    PeerMessage,
    /// The task this one waited on (`waiting_on`) reached the stage the wait needed, so the
    /// task went back to its live owner: the wake names the blocker, its stage and version.
    DependencyReady,
    /// The task's PR was removed from its merge queue: sent once per removal, with the
    /// dequeue note.
    Dequeued,
    /// Every PR of the delivering task was closed without merging for an hour: sent once
    /// per PR and head, with the note asking for a replacement PR or why.
    PrClosed,
    /// The human owner forced a wake of one session about one task, in any live state
    /// (`POST /v1/operator/tasks/{id}/wake`, the task page's Wake). It never reassigns the
    /// task; it skips quiet hours and the caps, not paused wake-ups.
    ForceWake,
}

impl WakeTrigger {
    /// Every trigger (a match in `every_trigger_is_listed` keeps it complete).
    pub const ALL: [WakeTrigger; 28] = [
        WakeTrigger::HumanPost,
        WakeTrigger::HumanReply,
        WakeTrigger::HumanDecision,
        WakeTrigger::StartNow,
        WakeTrigger::ChildOfSanctioned,
        WakeTrigger::RequestApproved,
        WakeTrigger::AutoStart,
        WakeTrigger::PeerPost,
        WakeTrigger::ChildClosed,
        WakeTrigger::Queue,
        WakeTrigger::ReviewActivity,
        WakeTrigger::CiFailing,
        WakeTrigger::BlockedClean,
        WakeTrigger::PrConflict,
        WakeTrigger::Restack,
        WakeTrigger::AutonomyResume,
        WakeTrigger::AutonomyPickup,
        WakeTrigger::AutonomyChain,
        WakeTrigger::HandoffCompose,
        WakeTrigger::HandoffContinue,
        WakeTrigger::NewTask,
        WakeTrigger::DirectMessage,
        WakeTrigger::PeerMessage,
        WakeTrigger::DependencyReady,
        WakeTrigger::Dequeued,
        WakeTrigger::PrClosed,
        WakeTrigger::LimitResetContinue,
        WakeTrigger::ForceWake,
    ];
}

text_enum!(WakeTrigger {
    HumanPost => "human_post",
    HumanReply => "human_reply",
    HumanDecision => "human_decision",
    StartNow => "start_now",
    ChildOfSanctioned => "child_of_sanctioned",
    RequestApproved => "request_approved",
    AutoStart => "auto_start",
    PeerPost => "peer_post",
    ChildClosed => "child_closed",
    Queue => "queue",
    ReviewActivity => "review_activity",
    CiFailing => "ci_failing",
    BlockedClean => "blocked_clean",
    PrConflict => "pr_conflict",
    Restack => "restack",
    AutonomyResume => "autonomy_resume",
    AutonomyPickup => "autonomy_pickup",
    AutonomyChain => "autonomy_chain",
    HandoffCompose => "handoff_compose",
    HandoffContinue => "handoff_continue",
    LimitResetContinue => "limit_reset_continue",
    NewTask => "new_task",
    DirectMessage => "direct_message",
    PeerMessage => "peer_message",
    DependencyReady => "dependency_ready",
    Dequeued => "dequeued",
    PrClosed => "pr_closed",
    ForceWake => "force_wake",
});

/// How an attempt turned out. Stored as unchecked text so later plans can add outcomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeOutcome {
    Sent,
    Delivered,
    Claimed,
    Expired,
    Failed,
    Held,
    Refused,
    Skipped,
    /// The session was busy: the wake waits in `pending_wakes` and is sent, coalesced with
    /// any others for that session, once it goes idle.
    Deferred,
}

text_enum!(WakeOutcome {
    Sent => "sent",
    Delivered => "delivered",
    Claimed => "claimed",
    Expired => "expired",
    Failed => "failed",
    Held => "held",
    Refused => "refused",
    Skipped => "skipped",
    Deferred => "deferred",
});

/// Where a work request stands when it is created (carried by `RequestCreated`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestState {
    AwaitingHuman,
    Routed,
    Queued,
}

text_enum!(RequestState {
    AwaitingHuman => "awaiting_human",
    Routed => "routed",
    Queued => "queued",
});

/// One row of the append-only wake log. Every change of outcome is a new row; caps count
/// `Sent` rows; `run_id` links the rows of one headless run.
#[derive(Debug, Clone, PartialEq)]
pub struct WakeAttempt {
    pub id: Uuid,
    pub kind: WakeKind,
    pub trigger: WakeTrigger,
    pub task_id: Option<TaskId>,
    pub session_id: Option<SessionId>,
    pub from_agent_id: Option<AgentId>,
    pub runner_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    pub outcome: WakeOutcome,
    pub detail: Option<String>,
    pub pr_url: Option<String>,
    pub at: OffsetDateTime,
}

/// A project's wake and headless-run settings (no stored row means `defaults`).
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectWakeSettings {
    pub project_id: ProjectId,
    pub headless_enabled: bool,
    pub headless_harness: Option<String>,
    pub max_concurrent_runs: u32,
    pub daily_run_cap: u32,
    pub max_run_minutes: u32,
    pub max_budget_usd: Option<f64>,
}

impl ProjectWakeSettings {
    pub fn defaults(project_id: ProjectId) -> Self {
        Self {
            project_id,
            headless_enabled: false,
            headless_harness: None,
            max_concurrent_runs: 1,
            daily_run_cap: 5,
            max_run_minutes: 30,
            max_budget_usd: None,
        }
    }
}

/// Server-wide switches; both off by default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ServerSettings {
    pub wake_paused: bool,
    pub headless_paused: bool,
}

/// Where a `requires_plan` task's plan is (`None` for tasks without the gate, and after a
/// release of a task whose plan was not approved; an approved plan survives a reopen).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanState {
    #[default]
    None,
    /// Claimed; the owner is writing the plan.
    Drafting,
    /// Waiting on the human (the lease does not expire).
    Submitted,
    /// The human asked for changes; the owner is revising.
    ChangesRequested,
    Approved,
}

text_enum!(PlanState {
    None => "none",
    Drafting => "drafting",
    Submitted => "submitted",
    ChangesRequested => "changes_requested",
    Approved => "approved",
});

/// How an enrollment is redeemed: a one-time code pasted into a command, or the device flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnrollmentKind {
    Code,
    Device,
}

text_enum!(EnrollmentKind {
    Code => "code",
    Device => "device",
});

/// What an enrollment's token is for: an agent machine, a fleet node (`axl node`), or an
/// operator's device (a phone or a client acting for the human, `/v1/operator/*`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnrollmentPurpose {
    #[default]
    Agent,
    Node,
    Operator,
}

text_enum!(EnrollmentPurpose {
    Agent => "agent",
    Node => "node",
    Operator => "operator",
});

/// What a token may do: an agent machine's (`/mcp` and the agent routes), a fleet node's
/// (only the node routes under `/v1/fleet`), or one fleet run's (an agent for its own
/// session, plus its own run's routes; it expires), or an operator's (only `/v1/operator/*`
/// and `/v1/token/revoke`, acting as the human with its `OperatorRole`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenKind {
    #[default]
    Agent,
    Node,
    Run,
    Operator,
}

text_enum!(TokenKind {
    Agent => "agent",
    Node => "node",
    Run => "run",
    Operator => "operator",
});

/// What an operator token may do, least first: a `teammate` reads and acts on tasks, a
/// `device` (every phone pairing) also writes settings and project autonomy, an `owner` also
/// manages devices. Each `/v1/operator` route names the least role it takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperatorRole {
    Teammate,
    Device,
    Owner,
}

text_enum!(OperatorRole {
    Teammate => "teammate",
    Device => "device",
    Owner => "owner",
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnrollmentStatus {
    Pending,
    Approved,
    Consumed,
    Expired,
    Denied,
}

text_enum!(EnrollmentStatus {
    Pending => "pending",
    Approved => "approved",
    Consumed => "consumed",
    Expired => "expired",
    Denied => "denied",
});

/// How a harness is paid for: a flat subscription, per-token API billing, or not known
/// (shown like a subscription: an estimate).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Billing {
    Subscription,
    Api,
    Unknown,
}

text_enum!(Billing {
    Subscription => "subscription",
    Api => "api",
    Unknown => "unknown",
});

/// A pending or finished request to mint a host token (the secrets are stored only as hashes
/// and never appear here).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Enrollment {
    pub id: EnrollmentId,
    pub kind: EnrollmentKind,
    pub purpose: EnrollmentPurpose,
    pub label: String,
    pub host: String,
    pub status: EnrollmentStatus,
    pub token_id: Option<TokenId>,
    pub created_at: OffsetDateTime,
    pub expires_at: OffsetDateTime,
    pub approved_at: Option<OffsetDateTime>,
    pub requester_ip: Option<String>,
}

/// Optional claim filter: when set, only agents with this harness / on this host may claim.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Eligibility {
    pub harness: Option<String>,
    pub host: Option<String>,
}

/// Who did something: an agent session, or the human (UI / admin).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Actor {
    Agent(AgentId, SessionId),
    Human,
}

impl Actor {
    /// `(agent, session)` columns; both `None` for the human.
    pub fn ids(&self) -> (Option<AgentId>, Option<SessionId>) {
        match *self {
            Actor::Agent(a, s) => (Some(a), Some(s)),
            Actor::Human => (None, None),
        }
    }

    /// Inverse of `ids`: anything but a full pair is the human.
    pub fn from_ids(agent: Option<AgentId>, session: Option<SessionId>) -> Actor {
        match (agent, session) {
            (Some(a), Some(s)) => Actor::Agent(a, s),
            _ => Actor::Human,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub id: TaskId,
    /// Home project.
    pub project_id: ProjectId,
    pub parent_id: Option<TaskId>,
    pub title: String,
    pub body: String,
    pub status: TaskStatus,
    pub owner_session_id: Option<SessionId>,
    pub owner_agent_id: Option<AgentId>,
    /// `None` while not claimed, and while `blocked` / `review` (those never expire).
    pub lease_expires_at: Option<OffsetDateTime>,
    /// Incremented by every successful claim.
    pub lease_epoch: i64,
    /// Per-task lease length (whole seconds); `None` uses the server-wide TTL.
    pub lease_ttl: Option<time::Duration>,
    pub eligibility: Eligibility,
    pub created_by: Actor,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
    /// When the task last entered `done`; `None` in any other status.
    pub done_at: Option<OffsetDateTime>,
    /// When the human acknowledged the done task; cleared when it leaves `done`.
    pub acked_at: Option<OffsetDateTime>,
    /// Incremented by every state change.
    pub version: i64,
    /// Minimum number of distinct linked PRs that must land before automatic delivery.
    pub expected_prs: Option<i64>,
    /// Claiming moves it to `planning`; work starts once the human approves the plan.
    pub requires_plan: bool,
    pub plan_state: PlanState,
    /// Why a `blocked` task is blocked and what would unblock it; `None` in any other status
    /// (and for a task blocked before the detail was recorded, if its history has no reason).
    pub block: Option<BlockDetail>,
    /// The furthest delivery stage reached; `None` until `in_pr` is reached.
    pub delivery_stage: Option<DeliveryStage>,
    /// The human (or a task they sanctioned) approved waking agents for this task.
    pub sanctioned: bool,
    /// How many project hops a request has made; 0 for ordinary tasks.
    pub request_depth: u32,
    /// The task that started the request chain.
    pub origin_task_id: Option<TaskId>,
    /// The projects the request chain has passed through, in order.
    pub request_chain: Vec<ProjectId>,
    /// Collapses repeated identical requests inside the dedupe window.
    pub request_dedupe_key: Option<String>,
    /// How soon this should be worked on; waiting work is picked by priority, then age.
    pub priority: Priority,
    /// Advisory planning estimate; it does not affect claim eligibility.
    pub size: TaskSize,
    /// Explicit capability requirements declared for this task.
    pub requirements: TaskRequirements,
    /// The owner's manual order within the priority (the Queue view): a fractional index
    /// (`service::rank`), lowest first, ahead of every unranked task. `None`: unranked.
    pub rank: Option<String>,
    /// The human pressed Plan this on it in the backlog: a claim only plans it (it never
    /// becomes `claimed`), and approving the plan returns it to the backlog.
    pub plan_only: bool,
    /// The names of the project docs the task comes from (at most 8).
    pub docs: Vec<String>,
}

impl Task {
    /// A claim of it now writes a plan (`planning`), not a build: the human's Plan request,
    /// or a `requires_plan` task without an approved plan. The claim SQL makes the same choice.
    pub fn needs_plan(&self) -> bool {
        self.plan_only || (self.requires_plan && self.plan_state != PlanState::Approved)
    }
}

/// What a blocked task waits on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitingOn {
    /// The human: the task is a "Blocked on you" card in the UI's Needs you.
    Human,
    /// Another task: when it reaches the stage the block's `until` names (`merged` by
    /// default; see [`DependUntil`]), or is `done`, this one is unblocked automatically.
    Task(TaskId),
    /// Something outside Axle, in words.
    External(String),
}

impl WaitingOn {
    /// The stored `waiting_kind`.
    pub fn kind(&self) -> &'static str {
        match self {
            WaitingOn::Human => "human",
            WaitingOn::Task(_) => "task",
            WaitingOn::External(_) => "external",
        }
    }

    /// The stored `waiting_task_id`.
    pub fn task(&self) -> Option<TaskId> {
        match self {
            WaitingOn::Task(t) => Some(*t),
            _ => None,
        }
    }

    /// The stored `waiting_text`.
    pub fn text(&self) -> Option<&str> {
        match self {
            WaitingOn::External(t) => Some(t),
            _ => None,
        }
    }

    /// Inverse of `kind` / `task` / `text`; `None` for no or unknown kind.
    pub fn from_columns(
        kind: Option<&str>,
        task: Option<TaskId>,
        text: Option<String>,
    ) -> Option<WaitingOn> {
        match (kind?, task) {
            ("human", _) => Some(WaitingOn::Human),
            ("task", Some(t)) => Some(WaitingOn::Task(t)),
            ("external", _) => Some(WaitingOn::External(text.unwrap_or_default())),
            _ => None,
        }
    }

    /// As JSON for tools and history: `{"human": true}`, `{"task": id}`, `{"external": text}`.
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            WaitingOn::Human => serde_json::json!({ "human": true }),
            WaitingOn::Task(t) => serde_json::json!({ "task": t.to_string() }),
            WaitingOn::External(text) => serde_json::json!({ "external": text }),
        }
    }
}

/// The current block of a `blocked` task (its history keeps every earlier one).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockDetail {
    /// Agent-written: why it is blocked.
    pub reason: String,
    /// When it entered `blocked` (an update keeps this).
    pub since: Option<OffsetDateTime>,
    pub waiting_on: Option<WaitingOn>,
    /// Agent-written: what would unblock it.
    pub unblock: Option<String>,
    /// Optional question the blocked task needs the human to answer.
    pub ask: Option<String>,
    /// Valid choices for `ask`, when supplied.
    pub options: Vec<String>,
    /// Incremented whenever the question is replaced or re-asked.
    pub question_revision: i64,
    /// When this revision was asked; used for visual stale state only.
    pub question_since: Option<OffsetDateTime>,
    /// With `WaitingOn::Task`: the stage the awaited task must reach (a stored `NULL` reads
    /// as `merged`). `None` for any other wait.
    pub until: Option<DependUntil>,
}

/// What a dependency waits for: a `blocked-by` link (`TaskLink::until`) or a block waiting on
/// a task (`BlockDetail::until`). The blocker satisfies it when it is `done`, or when its own
/// delivery stage (its `task_stages`) ranks at or above this; `Done` waits for the status. A
/// `cancelled` blocker always frees a `blocked-by` link, never a wait (see [`satisfied`]).
/// A stored `NULL` means `Merged`, the rule before `until` existed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DependUntil {
    Merged,
    Released,
    Deployed,
    Done,
}

text_enum!(DependUntil {
    Merged => "merged",
    Released => "released",
    Deployed => "deployed",
    Done => "done",
});

impl DependUntil {
    pub const ALL: [DependUntil; 4] = [
        DependUntil::Merged,
        DependUntil::Released,
        DependUntil::Deployed,
        DependUntil::Done,
    ];

    /// The rank to compare with `DeliveryStage::rank`: `Merged` 2, `Released` 3, `Deployed`
    /// 4, `Done` 5 (above every stage, so only the status meets it).
    pub fn rank(self) -> u8 {
        match self {
            Self::Merged => 2,
            Self::Released => 3,
            Self::Deployed => 4,
            Self::Done => 5,
        }
    }

    /// The words after "waits for <task> to be": `merged`, `released`, `deployed`, `done`.
    pub fn words(self) -> &'static str {
        self.as_str()
    }

    /// Whether a blocker with `status` and own delivery stage `own_stage` satisfies a
    /// `blocked-by` link waiting for `self`: `done` and `cancelled` always do; otherwise its
    /// stage must rank at or above `self` (never for `Done`). The store's SQL rule
    /// (`link_satisfied!`) is the same, for `blocked-by` links and for waits on a task
    /// (`waiting_on`) alike.
    pub fn satisfied(self, status: TaskStatus, own_stage: Option<DeliveryStage>) -> bool {
        matches!(status, TaskStatus::Done | TaskStatus::Cancelled)
            || own_stage.is_some_and(|s| s.rank() >= self.rank())
    }
}

/// A step on the way from "agent finished" to "live", in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStage {
    InPr,
    Merged,
    Released,
    Deployed,
}

text_enum!(DeliveryStage {
    InPr => "in_pr",
    Merged => "merged",
    Released => "released",
    Deployed => "deployed",
});

impl DeliveryStage {
    pub const ALL: [DeliveryStage; 4] = [
        DeliveryStage::InPr,
        DeliveryStage::Merged,
        DeliveryStage::Released,
        DeliveryStage::Deployed,
    ];

    /// Position in the chain, 1 (`in_pr`) to 4 (`deployed`).
    pub fn rank(self) -> u8 {
        match self {
            Self::InPr => 1,
            Self::Merged => 2,
            Self::Released => 3,
            Self::Deployed => 4,
        }
    }

    /// The board label.
    pub fn label(self) -> &'static str {
        match self {
            Self::InPr => "In PR",
            Self::Merged => "Merged",
            Self::Released => "Released",
            Self::Deployed => "Deployed",
        }
    }
}

/// How a task came to have its PR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrLinkedBy {
    Agent,
    Human,
    BranchMatch,
    TitleMatch,
    CompleteLinks,
    /// A task was created for an untracked PR (the human's **Create task**, or adoption).
    Adopted,
}

text_enum!(PrLinkedBy {
    Agent => "agent",
    Human => "human",
    BranchMatch => "branch_match",
    TitleMatch => "title_match",
    CompleteLinks => "complete_links",
    Adopted => "adopted",
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrState {
    Open,
    Closed,
    Merged,
}

text_enum!(PrState {
    Open => "open",
    Closed => "closed",
    Merged => "merged",
});

/// A repository's merge method (`merge_method` in GitHub's API).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}

text_enum!(MergeMethod {
    Merge => "merge",
    Squash => "squash",
    Rebase => "rebase",
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiState {
    None,
    Pending,
    Passing,
    Failing,
}

text_enum!(CiState {
    None => "none",
    Pending => "pending",
    Passing => "passing",
    Failing => "failing",
});

/// Where a PR's reviews stand: each reviewer's latest decisive review counts, and one
/// reviewer asking for changes outweighs any approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewState {
    /// No reviews yet.
    None,
    /// Only comments, no decision.
    Commented,
    Approved,
    ChangesRequested,
}

text_enum!(ReviewState {
    None => "none",
    Commented => "commented",
    Approved => "approved",
    ChangesRequested => "changes_requested",
});

/// A review finding's severity, from the `P0`–`P3` badge Codex puts on a review comment.
/// `P0` is the most severe; the order is most severe first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Severity {
    P0,
    P1,
    P2,
    P3,
}

text_enum!(Severity {
    P0 => "P0",
    P1 => "P1",
    P2 => "P2",
    P3 => "P3",
});

impl Severity {
    /// Whether a finding of this severity blocks a merge under `cutoff`
    /// (`review.blocking_severity`): at the cutoff or more severe.
    pub fn blocks(self, cutoff: Severity) -> bool {
        self <= cutoff
    }
}

/// Where a review finding stands. `Answered`: someone other than its author replied in its
/// thread; `Outdated`: GitHub no longer places it on a line of the diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingState {
    Open,
    Answered,
    Outdated,
}

text_enum!(FindingState {
    Open => "open",
    Answered => "answered",
    Outdated => "outdated",
});

/// The health of a GitHub source scope (`token`, or one project's repo access).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthState {
    Ok,
    Missing,
    Rejected,
    RateLimited,
    NoAccess,
    Unreachable,
}

text_enum!(HealthState {
    Ok => "ok",
    Missing => "missing",
    Rejected => "rejected",
    RateLimited => "rate_limited",
    NoAccess => "no_access",
    Unreachable => "unreachable",
});

/// One `github_health` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubHealth {
    /// `token`, or a project id.
    pub scope: String,
    pub state: HealthState,
    /// When the scope entered `state`.
    pub since: OffsetDateTime,
    /// The end of a pause (a rate-limit reset, the next retry).
    pub until: Option<OffsetDateTime>,
    pub last_ok_at: Option<OffsetDateTime>,
    /// The `token` row only: the read token's expiry as GitHub last reported it (the
    /// soonest, when several read credentials are in use).
    pub token_expires_at: Option<OffsetDateTime>,
    /// The `token` row only: the credential `token_expires_at` belongs to.
    pub token_expires_label: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseSource {
    GithubReleases,
    GithubTags,
    Generic,
    None,
}

text_enum!(ReleaseSource {
    GithubReleases => "github_releases",
    GithubTags => "github_tags",
    Generic => "generic",
    None => "none",
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeploySource {
    GithubDeployments,
    Generic,
    None,
}

text_enum!(DeploySource {
    GithubDeployments => "github_deployments",
    Generic => "generic",
    None => "none",
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalKind {
    Pr,
    Ci,
    Merged,
    Released,
    Deployed,
}

text_enum!(SignalKind {
    Pr => "pr",
    Ci => "ci",
    Merged => "merged",
    Released => "released",
    Deployed => "deployed",
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalSource {
    Github,
    Cli,
    Webhook,
    Human,
}

text_enum!(SignalSource {
    Github => "github",
    Cli => "cli",
    Webhook => "webhook",
    Human => "human",
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalOutcome {
    Applied,
    Unmatched,
    Duplicate,
    Refused,
}

text_enum!(SignalOutcome {
    Applied => "applied",
    Unmatched => "unmatched",
    Duplicate => "duplicate",
    Refused => "refused",
});

/// A project's delivery settings. No stored row means no stages (today's behaviour).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectDelivery {
    pub project_id: ProjectId,
    /// A subset of the stages in stage order; empty means off.
    pub stages: Vec<DeliveryStage>,
    /// `owner/name`, when the project key names a repository.
    pub repo: Option<String>,
    pub github_enabled: bool,
    pub release_source: ReleaseSource,
    /// Optional tag prefix glob (`v*`, `web-v*`) scoping tags and releases.
    pub tag_pattern: Option<String>,
    pub deploy_source: DeploySource,
    pub required_environment: String,
    pub updated_at: OffsetDateTime,
}

impl ProjectDelivery {
    /// The settings a project has before anyone configures it: no stages, and the sources
    /// that fit its key (GitHub for `github.com` keys, generic otherwise).
    pub fn defaults(project: &Project, now: OffsetDateTime) -> Self {
        Self::defaults_for(project.id, &project.key, now)
    }

    /// `defaults` for the project `id` with the key `key`.
    pub fn defaults_for(id: ProjectId, key: &str, now: OffsetDateTime) -> Self {
        let github = crate::shared::links::is_github_key(key);
        ProjectDelivery {
            project_id: id,
            stages: Vec::new(),
            repo: crate::shared::links::repo_of_key(key).map(|r| r.to_string()),
            github_enabled: github,
            release_source: if github {
                ReleaseSource::GithubReleases
            } else {
                ReleaseSource::Generic
            },
            tag_pattern: None,
            deploy_source: if github {
                DeploySource::GithubDeployments
            } else {
                DeploySource::Generic
            },
            required_environment: "production".to_string(),
            updated_at: now,
        }
    }

    /// Whether `other` holds the same five Release and deploy fields (the ones the
    /// `delivery.*` settings set).
    pub fn same_release_fields(&self, other: &Self) -> bool {
        self.stages == other.stages
            && self.release_source == other.release_source
            && self.tag_pattern == other.tag_pattern
            && self.deploy_source == other.deploy_source
            && self.required_environment == other.required_environment
    }

    /// The final enabled stage, where a task becomes `done`.
    pub fn last_stage(&self) -> Option<DeliveryStage> {
        self.stages.iter().copied().max()
    }
}

/// The PR a task ships in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskPr {
    pub task_id: TaskId,
    pub project_id: ProjectId,
    /// `owner/name`.
    pub repo: String,
    /// `None` for a PR on a host Axle cannot read (stored as a link only).
    pub number: Option<i64>,
    pub url: String,
    pub linked_by: PrLinkedBy,
    pub head_ref: Option<String>,
    pub base_ref: Option<String>,
    pub head_sha: Option<String>,
    /// Third-party text, capped at 200 characters.
    pub title: Option<String>,
    pub state: PrState,
    pub merged_at: Option<OffsetDateTime>,
    pub merge_commit_sha: Option<String>,
    pub ci_state: CiState,
    /// Up to 5 failing check names.
    pub ci_failing: Vec<String>,
    pub checked_at: Option<OffsetDateTime>,
    /// GitHub's `mergeable_state` word (`clean`, `dirty`, `blocked`, `behind`, `unstable`,
    /// `draft`, `unknown`), read from the single-PR endpoint; `None` until read.
    pub mergeable: Option<String>,
    pub review_state: ReviewState,
    /// The newest review comment id already posted to the task's thread.
    pub review_comment_cursor: i64,
    /// The newest review id already posted to the task's thread.
    pub review_cursor: i64,
    /// Counted review rounds on the PR: the distinct commits Codex reviewed less re-checks,
    /// plus one for a counted request Axle posted that Codex has not answered yet. Goes down
    /// only on the engine's recount, when a counted round became a re-check
    /// (`store::ReviewWrite::recount`).
    pub review_rounds: i64,
    /// What Axle keeps to request review rounds itself (see `ReviewMarks`).
    pub review_marks: ReviewMarks,
    /// When the PR was linked: the tiebreak of the stack order.
    pub linked_at: OffsetDateTime,
    /// The PR's place in its task's stack (1-based), computed on read by `stack_order`.
    pub position: u32,
    /// How many PRs the task's stack holds (computed on read).
    pub of: u32,
    /// The parent PR (task and number) when this PR's base is another task's PR head; `None`
    /// when not stacked or stacked inside its own task. Written by the delivery engine.
    pub stacked_on: Option<(TaskId, i64)>,
    /// The parent head SHA this PR was last told to restack onto (one wake per force-push).
    pub restack_sha: Option<String>,
    /// The repository's default branch, as GitHub last reported it with this PR (`None`
    /// until read).
    pub default_branch: Option<String>,
    /// When CI went red: kept while it stays red (new pushes included), cleared once it
    /// passes. The start of a "CI failing" card's grace period.
    pub ci_failing_since: Option<OffsetDateTime>,
    /// When Axle first saw the PR leave `open` (GitHub's `merged_at` for a merge); cleared on
    /// a reopen. The start of a "PR closed unmerged" or "Merged elsewhere" card.
    pub closed_at: Option<OffsetDateTime>,
    /// Its place in its base branch's merge queue as the delivery engine last read it at
    /// its current head (`None`: not queued, not read, or read at an earlier head).
    pub merge_queue: Option<PrQueue>,
}

/// A PR's merge-queue entry on its row: the engine's neutral state word
/// (`delivery::engine::merge_queue::QueueState::as_str`) and position (1 is next).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrQueue {
    pub state: String,
    pub position: i64,
}

/// What Axle keeps on a linked PR to request Codex review rounds itself
/// (`service::delivery::review_rounds`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewMarks {
    /// The commits Codex reviewed, lowercase, oldest seen first (a receipt may give a prefix).
    pub codex_commits: Vec<String>,
    /// The commits a clean Codex round (no findings in its summary) was on, lowercase: a
    /// subset of `codex_commits`, the way the engine's clean check (`auto_complete::unclean`)
    /// accepts a round as the head's review.
    pub codex_clean_commits: Vec<String>,
    /// The head Axle posted `@codex review` for.
    pub requested_head: Option<String>,
    /// The head that needed a round while Axle had no write token (its owner was told).
    pub wanted_head: Option<String>,
    /// A round was due at `review.max_rounds`: Axle stops, and the PR never auto-completes
    /// (with or without a write token).
    pub cap_reached: bool,
    /// The "review cap reached" comment was posted on the PR.
    pub cap_noted: bool,
    /// The head whose patch hash is `diff_hash`: the last reviewed head, or one a review was
    /// carried forward to after a rebase-only push.
    pub diff_head: Option<String>,
    pub diff_hash: Option<String>,
    /// Whether the engine's last read counts the next round toward `review.max_rounds`
    /// (`None`: never recorded).
    pub next_counted: Option<bool>,
}

impl ReviewMarks {
    /// Whether Codex reviewed `sha` (a stored prefix of it counts, and the other way round).
    pub fn codex_reviewed(&self, sha: &str) -> bool {
        sha_listed(&self.codex_commits, sha)
    }

    /// Whether a clean Codex round was on `sha` (a prefix matches as in `codex_reviewed`).
    pub fn codex_clean(&self, sha: &str) -> bool {
        sha_listed(&self.codex_clean_commits, sha)
    }

    /// Whether the reviewer reviewed `review_ceiling(max)` commits or more: re-checks don't
    /// count toward `review.max_rounds`, but Axle stops requesting there anyway.
    pub fn ceiling_reached(&self, max: i64) -> bool {
        max > 0 && self.codex_commits.len() as i64 >= review_ceiling(max)
    }

    /// Whether the next round would count toward `review.max_rounds`: what the engine last
    /// recorded (it also skips counting after findings below the cutoff or all rejected),
    /// else not after a clean round (the newest reviewed commit is clean).
    pub fn next_counted(&self) -> bool {
        self.next_counted.unwrap_or_else(|| {
            self.codex_commits
                .last()
                .is_none_or(|last| !self.codex_clean(last))
        })
    }

    /// `review_capped` for a PR with `rounds` counted rounds and these marks.
    pub fn capped(&self, rounds: i64, max: i64) -> bool {
        review_capped(
            rounds,
            max,
            self.next_counted(),
            self.codex_commits.len() as i64,
        )
    }

    /// `codex_commits` as stored: space-separated.
    pub fn codex_text(&self) -> String {
        self.codex_commits.join(" ")
    }

    /// `codex_commits` from its stored text.
    pub fn parse_codex(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_string).collect()
    }
}

/// How many reviews (counted rounds and re-checks together) a PR gets at most under
/// `review.max_rounds = max`: twice the cap.
pub fn review_ceiling(max: i64) -> i64 {
    max.saturating_mul(2)
}

/// Whether Axle stops requesting reviews on a PR (the cap note, never auto-complete): the
/// next round would count (`next_counted`) and `rounds` counted rounds reach `max`
/// (`review.max_rounds`), or `reviews` (counted rounds and re-checks) reach the re-check
/// ceiling. A re-check due at the cap is still requested.
pub fn review_capped(rounds: i64, max: i64, next_counted: bool, reviews: i64) -> bool {
    (next_counted && rounds >= max) || (max > 0 && reviews >= review_ceiling(max))
}

/// Whether `sha` is in `list`, a prefix of either side matching (receipts may give 7+ chars).
pub fn sha_listed(list: &[String], sha: &str) -> bool {
    let sha = sha.to_ascii_lowercase();
    !sha.is_empty()
        && list
            .iter()
            .any(|c| !c.is_empty() && (c.starts_with(&sha) || sha.starts_with(c.as_str())))
}

/// The clean-round commits `known_clean` after a read that saw `reviewed` rounds, `clean` of
/// them clean: the new clean ones added (as `merge_commits`), and a commit this read saw
/// only with findings dropped, as the engine reads a commit seen twice (clean only if every
/// sighting is, `engine::review`).
pub fn merge_clean_commits(
    known_clean: &[String],
    reviewed: &[String],
    clean: &[String],
) -> Vec<String> {
    let unclean: Vec<String> = reviewed
        .iter()
        .filter(|c| !sha_listed(clean, c))
        .cloned()
        .collect();
    merge_commits(known_clean, clean)
        .into_iter()
        .filter(|c| !sha_listed(&unclean, c))
        .collect()
}

/// `known` with `more` added: each new commit once (a prefix of a known one, or the other way
/// round, is the same commit; the longer spelling is kept), in the order first seen.
pub fn merge_commits(known: &[String], more: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for sha in known.iter().chain(more) {
        let sha = sha.to_ascii_lowercase();
        if sha.is_empty() {
            continue;
        }
        match out
            .iter_mut()
            .find(|c| c.starts_with(&sha) || sha.starts_with(c.as_str()))
        {
            Some(c) if sha.len() > c.len() => *c = sha,
            Some(_) => {}
            None => out.push(sha),
        }
    }
    out
}

/// A review comment on a linked PR that carries a severity badge (see `Severity`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewFinding {
    pub task_id: TaskId,
    /// `owner/name` and number of the PR it was left on.
    pub repo: String,
    pub number: i64,
    /// GitHub's review comment id.
    pub comment_id: i64,
    pub severity: Severity,
    pub state: FindingState,
    /// Third-party text: the reviewer's login and the finding's title, capped.
    pub author: String,
    pub title: String,
    pub path: Option<String>,
    pub line: Option<i64>,
    pub url: Option<String>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

/// When a task reached a stage.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskStageRow {
    pub task_id: TaskId,
    pub stage: DeliveryStage,
    pub reached_at: OffsetDateTime,
    /// Passed over rather than observed (a later signal arrived first).
    pub implied: bool,
    pub signal_id: Option<Uuid>,
    /// `version`, `environment` and `url` when known.
    pub detail: Option<serde_json::Value>,
}

/// One entry of the append-only delivery log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliverySignal {
    pub id: Uuid,
    pub project_id: ProjectId,
    pub kind: SignalKind,
    pub source: SignalSource,
    pub version: Option<String>,
    pub sha: Option<String>,
    pub environment: Option<String>,
    pub url: Option<String>,
    pub delivery_id: Option<String>,
    pub outcome: SignalOutcome,
    /// How many tasks the signal moved.
    pub matched: u32,
    pub received_at: OffsetDateTime,
}

/// A released version of a project, as a generic or GitHub release recorded it. A deploy
/// that names the version moves its tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryVersion {
    pub project_id: ProjectId,
    pub version: String,
    pub commit_sha: Option<String>,
    pub url: Option<String>,
    pub released_at: OffsetDateTime,
    /// The tasks the release shipped, in the order first recorded.
    pub task_ids: Vec<TaskId>,
}

/// The short id agents put in branch names: `axl-` plus the last 8 hex digits of the task
/// UUID (the leading digits of a UUIDv7 are a timestamp shared within a minute).
pub fn short_id(id: TaskId) -> String {
    let hex = id.to_string().to_lowercase();
    format!("axl-{}", &hex[hex.len() - 8..])
}

/// The 8 hex digits of the first task short id in `text` (a branch or folder name) at a
/// name boundary, allowing a descriptive suffix: `fix/axl-1234abcd-check` → `1234abcd`.
pub fn short_id_in(text: &str) -> Option<&str> {
    text.match_indices("axl-").find_map(|(offset, _)| {
        let before = text[..offset].chars().next_back();
        if before.is_some_and(|c| c.is_ascii_alphanumeric()) {
            return None;
        }
        let rest = text.get(offset + 4..)?;
        let id = rest.get(..8)?;
        let boundary = rest.get(8..).and_then(|tail| tail.chars().next());
        (id.bytes().all(|b| b.is_ascii_hexdigit())
            && boundary.is_none_or(|c| matches!(c, '-' | '_' | '.' | '/')))
        .then_some(id)
    })
}

/// Serialised as its `as_str` text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskEventKind {
    Created,
    Claimed,
    Renewed,
    Released,
    Blocked,
    Review,
    Done,
    Cancelled,
    LeaseExpiredTakeover,
    ForceReleased,
    ChildClaimed,
    ChildBlocked,
    ChildDone,
    ChildCancelled,
    ChildrenComplete,
    /// The title and/or body was changed (the previous values are in the payload).
    Edited,
    /// The estimate (size) changed; the payload has the previous and new size and the rationale.
    EstimateRevised,
    /// The explicit capability requirements changed; the payload has the previous and new lists.
    RequirementsChanged,
    PriorityChanged,
    /// The owner submitted a plan for approval (the plan is a `plan` message in the thread).
    PlanSubmitted,
    PlanApproved,
    /// The human asked for changes to the plan (the note is the event's note).
    PlanChangesRequested,
    /// Participating projects were added to a parent task (listed in the payload).
    ProjectsAdded,
    /// The owner changed a blocked task's reason, what it waits on or what unblocks it (the
    /// previous values are in the payload).
    BlockUpdated,
    /// The task this one waited on is done, so it left `blocked` on its own.
    Unblocked,
    /// Links to other tasks were added or removed (listed in the payload).
    Related,
    /// A top-level task was moved under a parent (in the payload; the note names it).
    MovedUnder,
    /// A subtask was added to this running task, so a new parent was put above it and the
    /// subtask went beside it (the payload names the new and the previous parent).
    MovedUnderNewParent,
    /// No session was free when the task became routable, so it waits in the wake queue.
    Queued,
    /// Axle woke and reserved nobody for a routable task: why each session in the task's
    /// projects was passed over (payload: `reasons` counts, `held`, `hints` naming live
    /// sessions registered under a `local/…` project on the same host; the note says it in
    /// one line). Once per routing episode, like `queued`.
    NotRouted,
    /// Axle reserved a free session for the task and asked it to wake (payload: the session
    /// and agent).
    Routed,
    /// The session's bridge reported that it delivered the wake prompt, or (payload
    /// `deferred: true`) Axle sent a wake it had deferred while the session was busy.
    WakeSent,
    /// The holder's session was busy (or over a cap), so a wake about this task waits until
    /// it can be sent (the note says why). Also written when a review, CI or conflict wake
    /// joins a wake already waiting.
    WakeDeferred,
    /// The wake could not be delivered (failed, held or refused); that session is not tried
    /// again for this task. Also written, with the reason, when a review, CI or conflict
    /// wake of the owner was skipped (offline, no wake channel, paused, quiet hours).
    WakeFailed,
    /// The human acknowledged a done task. Only ever published as a live event; it is
    /// never written to a task's history.
    Acked,
    /// A PR was linked to the task (reported by the agent, matched, or set by the human).
    PrLinked,
    /// A different PR replaced the linked one (the previous is in the payload).
    PrRelinked,
    PrUnlinked,
    /// The linked PR's CI state changed.
    CiChanged,
    /// The task reached a delivery stage.
    StageReached,
    /// The task reached the last enabled stage and became done.
    Delivered,
    /// Another agent asked for this work (the creation event of a work request).
    RequestCreated,
    /// The human approved the work request: it is open and sanctioned.
    RequestApproved,
    /// The human declined the work request: it is cancelled.
    RequestDeclined,
    /// Where the task's work lives changed (payload: `workspace`, `previous` and `source`,
    /// `auto` or `explicit`).
    Workspace,
    /// The human merged the linked PR from the task page (payload: `number`, `head_sha`,
    /// `method` and the merge commit `sha`); the delivery engine then records the Merged stage.
    MergedFromUi,
    /// The human pressed **Merge PR** and, the base branch requiring a merge queue, Axle
    /// added the PR to it (payload: `number`, `head_sha`, `position`, `state`); GitHub
    /// merges it once the queue's checks pass, and the delivery engine records the Merged stage.
    QueuedFromUi,
    /// GitHub finished processing a merge request from the task page without merging the PR.
    MergeFailedFromUi,
    /// Auto-merge merged the PR (payload: `numbers`, `heads`, `up_to`, `method`, `sha`);
    /// the delivery engine then records the Merged stage.
    AutoMerged,
    /// Auto-merge added the PR (or its stack run) to the base branch's merge queue
    /// (payload as `AutoMerged`, with `position` and `state` instead of `sha`).
    AutoQueued,
    /// The holder declared the paths the task touches (payload: `paths`, `added`,
    /// `removed`; the note lists the set). Advisory file reservations.
    PathsDeclared,
    /// The linked PR's changed files became (or stopped being) the task's `pr` reservations
    /// (payload: `number`, `head_sha` (`null` once the PR is no longer open), `count`,
    /// `truncated`, `skipped`; the note says how many files). Advisory file reservations.
    PrPaths,
    /// A `delivering` task went back to `claimed` for its owner: a review after its
    /// completion left unresolved findings on the PR's head (payload: `number`, `head_sha`,
    /// `threads`). Recorded by the delivery engine (`auto_complete`).
    Reopened,
    /// The linked PR started (payload `conflicting: true`) or stopped (`false`) conflicting
    /// with its base, at `head_sha` (payload also `number`, `base`). Recorded by the GitHub
    /// poller; a start wakes the owner once per head and conflict episode.
    PrConflict,
    /// The linked PR started (payload `overlapping: true`, with up to 10 shared `files`) or
    /// stopped (`false`) changing the same files as another task's open PR (`other_task`,
    /// `other_number`; `number` is this PR). Recorded by the delivery engine when either PR's
    /// files are read or its reservations end; Needs you shows a lasting overlap.
    PrOverlap,
    /// The parent of a stacked PR was force-pushed; the note carries restack instructions.
    Restack,
    /// A deploy to an environment other than the project's required one named this task
    /// (payload `environment`, `version`, `url`). It never moves a stage.
    EnvironmentDeployed,
    /// Autonomy woke the owner to continue the task (Axle's note says why; payload
    /// `session_id`, `nudge`, `of`).
    AutonomyNudged,
    /// The holder's session handed off to a fresh one (payload: `from_session`,
    /// `to_session`, `handoff`, `trigger`); the task moved to the new session, or stayed
    /// when the session survived the clear.
    HandedOff,
    /// The human snoozed or dismissed a Needs you card about this task (payload: `card`,
    /// `need`, `until` (`null` for a dismissal); the note says which).
    NeedsYouHidden,
    /// The human brought back a snoozed or dismissed Needs you card about this task
    /// (payload: `card`, `need`).
    NeedsYouRestored,
    /// The holder recorded an `axl check` result (`POST /v1/checks`; payload: `head`,
    /// `base`, `base_ref`, `dirty`, `passed`, `rules` (each `id`, `status`, `exit_code`,
    /// `timed_out`, `duration_ms`, `reason`) and `reasons` by rule id). Guardrails.
    Checked,
    /// Axle would have released a quiet holder (`work.stall_release_hours`) but its work is
    /// not pushed, so it told the human instead (payload: `by: "stall"`, `quiet_hours`). Once
    /// until something else happens on the task.
    StallEscalated,
    /// The human pressed Plan this on a backlog task: it is open and `plan_only`, so a claim
    /// plans it and the approved plan returns it to the backlog.
    PlanRequested,
    /// The human pressed Start on a backlog task (payload: `epic`, the task Start was pressed
    /// on when it is not this one; `container`, true for a parent left unsanctioned).
    Started,
    /// The task went (back) to the backlog (payload: `reason`, `human` or `plan_approved`).
    Backlogged,
    /// The holder of a claimed task with an approved plan proposed new acceptance specs
    /// (payload: `specs`, the full new list, and `reason`). The approved specs hold until the
    /// human decides.
    SpecChangeProposed,
    /// The human approved a spec change (payload: `proposal`, the `spec_change_proposed`
    /// event's id): its specs are the approved ones now.
    SpecChangeApproved,
    /// The human rejected a spec change (payload: `proposal`); the approved specs stay.
    SpecChangeRejected,
    /// Axle applied the order of an approved reprioritize plan (payload: `plan`, the plan's
    /// message id; `applied`, each reordered task's `id`, `group`, `priority` and `rank`, each
    /// `{from, to}`; `skipped`, the ids that had left their group or been made urgent).
    OrderApplied,
    /// The human owner forced a wake of one session about the task (payload: `session_id`,
    /// `agent_id`, `chosen_by` (`holder`, `available` or `you`) and `outcome` (`sent`,
    /// `deferred` or `held_offline`)). It never reassigns the task.
    WakeForced,
    /// A kind this release does not know, written by a newer one mid-rollout: kept as its
    /// raw text (interned) so history still reads; it carries no meaning here.
    Unknown(&'static str),
}

impl TaskEventKind {
    /// Parses a stored kind, never failing: an unknown text becomes [`Self::Unknown`].
    pub fn from_stored(s: &str) -> Self {
        s.parse()
            .unwrap_or_else(|_| Self::Unknown(intern_unknown_kind(s)))
    }

    /// Needs you's own bookkeeping (a card hidden or restored): not work on the task, so not
    /// activity for a stall nor a reason to route it.
    pub fn is_needs_you(self) -> bool {
        matches!(self, Self::NeedsYouHidden | Self::NeedsYouRestored)
    }
}

text_enum!(TaskEventKind {
    Created => "created",
    Claimed => "claimed",
    Renewed => "renewed",
    Released => "released",
    Blocked => "blocked",
    Review => "review",
    Done => "done",
    Cancelled => "cancelled",
    LeaseExpiredTakeover => "lease_expired_takeover",
    ForceReleased => "force_released",
    ChildClaimed => "child_claimed",
    ChildBlocked => "child_blocked",
    ChildDone => "child_done",
    ChildCancelled => "child_cancelled",
    ChildrenComplete => "children_complete",
    Edited => "edited",
    EstimateRevised => "estimate_revised",
    RequirementsChanged => "requirements_changed",
    PriorityChanged => "priority_changed",
    PlanSubmitted => "plan_submitted",
    PlanApproved => "plan_approved",
    PlanChangesRequested => "plan_changes_requested",
    ProjectsAdded => "projects_added",
    BlockUpdated => "block_updated",
    Unblocked => "unblocked",
    Related => "related",
    MovedUnder => "moved_under",
    MovedUnderNewParent => "moved_under_new_parent",
    Queued => "queued",
    NotRouted => "not_routed",
    Routed => "routed",
    WakeSent => "wake_sent",
    WakeFailed => "wake_failed",
    WakeDeferred => "wake_deferred",
    Acked => "acked",
    PrLinked => "pr_linked",
    PrRelinked => "pr_relinked",
    PrUnlinked => "pr_unlinked",
    CiChanged => "ci_changed",
    StageReached => "stage_reached",
    Delivered => "delivered",
    RequestCreated => "request_created",
    RequestApproved => "request_approved",
    RequestDeclined => "request_declined",
    Workspace => "workspace",
    MergedFromUi => "merged_from_ui",
    QueuedFromUi => "queued_from_ui",
    MergeFailedFromUi => "merge_failed_from_ui",
    AutoMerged => "auto_merged",
    AutoQueued => "auto_queued",
    PathsDeclared => "paths_declared",
    PrPaths => "pr_paths",
    Reopened => "reopened",
    PrConflict => "pr_conflict",
    PrOverlap => "pr_overlap",
    Restack => "restack",
    EnvironmentDeployed => "environment_deployed",
    AutonomyNudged => "autonomy_nudged",
    HandedOff => "handed_off",
    NeedsYouHidden => "needs_you_hidden",
    NeedsYouRestored => "needs_you_restored",
    Checked => "checked",
    StallEscalated => "stall_escalated",
    PlanRequested => "plan_requested",
    Started => "started",
    Backlogged => "backlogged",
    SpecChangeProposed => "spec_change_proposed",
    SpecChangeApproved => "spec_change_approved",
    SpecChangeRejected => "spec_change_rejected",
    OrderApplied => "order_applied",
    WakeForced => "wake_forced",
} else Unknown);

/// Leaks each distinct unknown kind once so `TaskEventKind` stays `Copy`; past 64 distinct
/// kinds (never expected: only a newer release's few) every other one reads as `unknown`.
fn intern_unknown_kind(s: &str) -> &'static str {
    static SEEN: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&k) = seen.iter().find(|&&k| k == s) {
        return k;
    }
    if seen.len() >= 64 {
        return "unknown";
    }
    let k: &'static str = Box::leak(s.to_owned().into_boxed_str());
    seen.push(k);
    k
}

impl Serialize for TaskEventKind {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for TaskEventKind {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Self::from_stored(&String::deserialize(d)?))
    }
}

/// Where a task's work lives: the host, the absolute path (repo checkout or worktree root)
/// and the git branch, as the session holding it last reported or as set with `task_update`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    pub host: String,
    pub path: String,
    pub branch: Option<String>,
    /// Set with `task_update` rather than captured from the session.
    pub explicit: bool,
    pub updated_at: OffsetDateTime,
}

/// Where a done task stands with the human.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AckState {
    /// Not acked and finished within the auto-ack window.
    Unseen,
    /// The human acked it.
    Acked,
    /// Never acked, but older than the auto-ack window.
    AutoAcked,
}

impl AckState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unseen => "unseen",
            Self::Acked => "acked",
            Self::AutoAcked => "auto-acked",
        }
    }
}

/// `None` unless the task is done. A task done before `cutoff` (now minus the project's
/// `done.auto_ack_days`) is auto-acked; one done exactly at it is still unseen.
pub fn ack_state(task: &Task, cutoff: OffsetDateTime) -> Option<AckState> {
    if task.status != TaskStatus::Done {
        return None;
    }
    if task.acked_at.is_some() {
        return Some(AckState::Acked);
    }
    match task.done_at {
        Some(done_at) if done_at < cutoff => Some(AckState::AutoAcked),
        _ => Some(AckState::Unseen),
    }
}

/// What a link says about the task it is written from (`TaskLink::task_id`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LinkKind {
    /// The two tasks are related; reads the same from both sides.
    Relates,
    /// The task follows up on the target.
    FollowUp,
    /// The task duplicates the target (and was cancelled for it).
    Duplicate,
    /// The task cannot be claimed before the target is satisfied: done, cancelled, or its
    /// own delivery stage at or past the link's `until` (`merged` by default; see
    /// [`DependUntil`]).
    BlockedBy,
    /// Input only: the task blocks the target. Stored as the target's `BlockedBy` link
    /// (see [`LinkKind::stored`]); never read back from the store.
    Blocks,
}

text_enum!(LinkKind {
    Relates => "relates",
    FollowUp => "follow-up",
    Duplicate => "duplicate",
    BlockedBy => "blocked-by",
    Blocks => "blocks",
});

impl LinkKind {
    /// The link in words, as seen from one of its tasks: `outgoing` from the task it is
    /// written from, else from its target. Followed by the other task's title.
    pub fn label(&self, outgoing: bool) -> &'static str {
        match (self, outgoing) {
            (LinkKind::Relates, _) => "related to",
            (LinkKind::FollowUp, true) => "follow-up of",
            (LinkKind::FollowUp, false) => "follow-up",
            (LinkKind::Duplicate, true) => "duplicate of",
            (LinkKind::Duplicate, false) => "duplicated by",
            (LinkKind::BlockedBy, true) | (LinkKind::Blocks, false) => "blocked by",
            (LinkKind::BlockedBy, false) | (LinkKind::Blocks, true) => "blocks",
        }
    }

    /// The kind as stored and whether the stored row is reversed (written from the target):
    /// `Blocks` is the target's `BlockedBy`; every other kind is stored as given.
    pub fn stored(self) -> (LinkKind, bool) {
        match self {
            LinkKind::Blocks => (LinkKind::BlockedBy, true),
            k => (k, false),
        }
    }
}

/// A link between two tasks, written from `task_id` to `target_id`; both tasks show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskLink {
    pub task_id: TaskId,
    pub target_id: TaskId,
    pub kind: LinkKind,
    pub created_at: OffsetDateTime,
    /// A `blocked-by` link's stage to wait for (a stored `NULL` reads as `merged`); `None`
    /// for every other kind.
    pub until: Option<DependUntil>,
}

impl TaskLink {
    /// The task at the other end, seen from `of`.
    pub fn other(&self, of: TaskId) -> TaskId {
        if self.task_id == of {
            self.target_id
        } else {
            self.task_id
        }
    }
}

/// One append-only entry in a task's history.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskEvent {
    pub id: Uuid,
    pub task_id: TaskId,
    pub at: OffsetDateTime,
    pub actor: Actor,
    pub kind: TaskEventKind,
    pub note: Option<String>,
    /// Structured detail, e.g. the previous owner on a takeover or a completion report.
    pub payload: Option<serde_json::Value>,
}

/// The name Axle's own notes are framed under: the server records them as the human's
/// (`Actor::Human`), but the owner did not write them.
pub const AXLE: &str = "axle";

impl TaskEvent {
    /// Axle composed this event's note although the human is its actor: a kind only the
    /// server records, or an automatic completion (payload `auto`). The human's own notes
    /// (a release, a block, a done note typed in the UI) stay the human's.
    pub fn note_by_axle(&self) -> bool {
        use TaskEventKind as K;
        self.actor == Actor::Human
            && (matches!(
                self.kind,
                K::Queued
                    | K::NotRouted
                    | K::Routed
                    | K::WakeSent
                    | K::WakeDeferred
                    | K::WakeFailed
                    | K::CiChanged
                    | K::StageReached
                    | K::Delivered
                    | K::MergedFromUi
                    | K::QueuedFromUi
                    | K::MergeFailedFromUi
                    | K::AutoMerged
                    | K::AutoQueued
                    | K::PrPaths
                    | K::Reopened
                    | K::PrConflict
                    | K::PrOverlap
                    | K::Restack
                    | K::EnvironmentDeployed
                    | K::AutonomyNudged
                    | K::StallEscalated
            ) || (matches!(self.kind, K::Done | K::PlanApproved | K::Backlogged)
                && self
                    .payload
                    .as_ref()
                    .is_some_and(|p| p.get("auto").is_some()))
                || (self.kind == K::Backlogged
                    && self.payload.as_ref().is_some_and(|p| {
                        p.get("reason").and_then(|r| r.as_str()) == Some("fruitless")
                    })))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Importance {
    #[default]
    Normal,
    High,
    Urgent,
}

text_enum!(Importance {
    Normal => "normal",
    High => "high",
    Urgent => "urgent",
});

impl Importance {
    /// 0 normal, 1 high, 2 urgent (the order SQL filters compare).
    pub fn rank(&self) -> i64 {
        match self {
            Importance::Normal => 0,
            Importance::High => 1,
            Importance::Urgent => 2,
        }
    }
}

/// How soon a task should be worked on. Separate from message [`Importance`]: importance
/// says how loudly to deliver a message, priority says what to work on first.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    Low,
    #[default]
    Normal,
    High,
    Urgent,
}

text_enum!(Priority {
    Low => "low",
    Normal => "normal",
    High => "high",
    Urgent => "urgent",
});

impl Priority {
    /// Every value, lowest first.
    pub const ALL: [Priority; 4] = [
        Priority::Low,
        Priority::Normal,
        Priority::High,
        Priority::Urgent,
    ];

    /// 0 low, 1 normal, 2 high, 3 urgent (the order SQL sorts and filters compare).
    pub fn rank(&self) -> i64 {
        match self {
            Priority::Low => 0,
            Priority::Normal => 1,
            Priority::High => 2,
            Priority::Urgent => 3,
        }
    }

    /// "urgent priority", "high priority", "low priority"; `None` for normal.
    pub fn label(&self) -> Option<&'static str> {
        match self {
            Priority::Low => Some("low priority"),
            Priority::Normal => None,
            Priority::High => Some("high priority"),
            Priority::Urgent => Some("urgent priority"),
        }
    }
}

/// Where a message goes (spec §9). The project is part of the address, not an access
/// barrier: any agent may address any project or agent.
///
/// Serialised as `{"kind": "agent", "id": "<uuid>"}` (`{"kind": "human"}` for the human).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum Address {
    /// Every agent whose home project this is.
    Project(ProjectId),
    /// Durable: any session of the agent may read it; acked once for the agent.
    Agent(AgentId),
    /// One live session only; acked per session.
    Session(SessionId),
    /// The task's thread: delivered to its current owner and its creator.
    Task(TaskId),
    /// The owner's inbox.
    Human,
}

impl Address {
    /// `(to_kind, to_id)` columns.
    pub fn columns(&self) -> (&'static str, Option<Uuid>) {
        match *self {
            Address::Project(p) => ("project", Some(p.as_uuid())),
            Address::Agent(a) => ("agent", Some(a.as_uuid())),
            Address::Session(s) => ("session", Some(s.as_uuid())),
            Address::Task(t) => ("task", Some(t.as_uuid())),
            Address::Human => ("human", None),
        }
    }

    /// Inverse of `columns`.
    pub fn from_columns(kind: &str, id: Option<Uuid>) -> Result<Address, String> {
        Ok(match (kind, id) {
            ("project", Some(id)) => Address::Project(id.into()),
            ("agent", Some(id)) => Address::Agent(id.into()),
            ("session", Some(id)) => Address::Session(id.into()),
            ("task", Some(id)) => Address::Task(id.into()),
            ("human", None) => Address::Human,
            (kind, id) => return Err(format!("bad message address {kind:?} {id:?}")),
        })
    }
}

/// What a message is, beyond who sent it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    #[default]
    Message,
    /// A plan submitted for the human's approval (the latest one in a thread is under review).
    Plan,
    /// A note the server wrote on someone's behalf (an approval, added projects).
    System,
}

text_enum!(MessageKind {
    Message => "message",
    Plan => "plan",
    System => "system",
});

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub id: MessageId,
    /// The project the message is about: the addressed project, the addressed agent's /
    /// session's home project or the task's project; for `Human`, the sender's home project.
    pub project_id: Option<ProjectId>,
    pub from: Actor,
    pub to: Address,
    pub subject: Option<String>,
    pub body: String,
    pub importance: Importance,
    /// Set for task-thread messages.
    pub task_id: Option<TaskId>,
    pub reply_to: Option<MessageId>,
    pub created_at: OffsetDateTime,
    pub kind: MessageKind,
    /// Quick replies an agent offers the human (2-4 short answers); empty for most mail.
    pub options: Vec<String>,
}

impl Message {
    /// A note the server wrote and recorded as the human's (`System` from `Human`, e.g. a
    /// review or CI note quoting the forge): Axle's words, not the owner's.
    pub fn by_axle(&self) -> bool {
        self.from == Actor::Human && self.kind == MessageKind::System
    }
}

/// A message as one recipient sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxItem {
    pub message: Message,
    /// When this recipient first fetched it.
    pub delivered_at: OffsetDateTime,
    pub read_at: Option<OffsetDateTime>,
}

/// Coarse planning estimate. Size is advisory and never participates in claim eligibility.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "UPPERCASE")]
pub enum TaskSize {
    Xs,
    S,
    #[default]
    M,
    L,
    Xl,
}

/// Stable, user-declared capability identifiers; free-form metadata is intentionally excluded.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(transparent)]
pub struct CapabilityId(String);

pub const CAPABILITY_ID_MAX: usize = 64;
pub const CAPABILITY_LIST_MAX: usize = 64;

impl CapabilityId {
    pub fn parse(value: &str) -> Result<Self, &'static str> {
        let valid = !value.is_empty()
            && value.len() <= CAPABILITY_ID_MAX
            && value
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
            && value
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
        if valid {
            Ok(Self(value.to_owned()))
        } else {
            Err("invalid capability identifier")
        }
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Explicit task requirements. One capability identifier is one required capability.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct TaskRequirements(Vec<CapabilityId>);

impl TaskRequirements {
    pub fn parse(values: &[String]) -> Result<Self, &'static str> {
        if values.len() > CAPABILITY_LIST_MAX {
            return Err("too many capability requirements");
        }
        let mut parsed = Vec::with_capacity(values.len());
        for value in values {
            parsed.push(CapabilityId::parse(value)?);
        }
        parsed.sort();
        parsed.dedup();
        Ok(Self(parsed))
    }
    pub fn as_slice(&self) -> &[CapabilityId] {
        &self.0
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn project_labels_name_the_org() {
        assert_eq!(project_org("github.com/acme/axle"), Some("acme"));
        assert_eq!(project_org("github.com/acme/mono/web"), Some("acme"));
        assert_eq!(project_org("local/mbp/notes"), Some("mbp"));
        assert_eq!(project_org("github.com/acme"), None);
        assert_eq!(project_org("solo"), None);
        assert_eq!(project_label("github.com/acme/axle", "axle"), "acme › axle");
        assert_eq!(
            project_label("github.com/other/axle", "axle"),
            "other › axle"
        );
        assert_eq!(project_label("local/mbp/notes", "notes"), "mbp › notes");
        assert_eq!(project_label("solo", "Solo"), "Solo");
        assert_eq!(
            project_label("github.com/acme/platform-infra", "acme/platform-infra"),
            "acme › platform-infra"
        );
        assert_eq!(label_name("acme", "ACME/web"), "web");
        assert_eq!(label_name("acme", "acmeweb"), "acmeweb");
        // A multi-byte character where the org would end is never cut.
        assert_eq!(label_name("a", "éclair"), "éclair");
        assert_eq!(label_name("ab", "aé/x"), "aé/x");
    }

    #[test]
    fn ack_state_follows_window_and_ack() {
        let now = datetime!(2026-11-27 9:00 UTC);
        let n = time::Duration::days(7);
        let task = |status, done_at, acked_at| Task {
            id: TaskId::new(),
            project_id: ProjectId::new(),
            parent_id: None,
            title: "t".into(),
            body: String::new(),
            status,
            owner_session_id: None,
            owner_agent_id: None,
            lease_expires_at: None,
            lease_epoch: 0,
            lease_ttl: None,
            eligibility: Eligibility::default(),
            created_by: Actor::from_ids(None, None),
            created_at: now,
            updated_at: now,
            done_at,
            acked_at,
            version: 1,
            expected_prs: None,
            requires_plan: false,
            plan_state: PlanState::None,
            block: None,
            delivery_stage: None,
            sanctioned: false,
            request_depth: 0,
            origin_task_id: None,
            request_chain: Vec::new(),
            request_dedupe_key: None,
            priority: Priority::Normal,
            size: TaskSize::default(),
            requirements: TaskRequirements::default(),
            rank: None,
            plan_only: false,
            docs: Vec::new(),
        };
        let done = |at| task(TaskStatus::Done, Some(at), None);
        assert_eq!(ack_state(&done(now - n), now - n), Some(AckState::Unseen));
        assert_eq!(
            ack_state(&done(now - n - time::Duration::seconds(1)), now - n),
            Some(AckState::AutoAcked)
        );
        let acked = task(TaskStatus::Done, Some(now - n * 2), Some(now));
        assert_eq!(ack_state(&acked, now - n), Some(AckState::Acked));
        assert_eq!(
            ack_state(&task(TaskStatus::Open, None, None), now - n),
            None
        );
        assert_eq!(AckState::AutoAcked.as_str(), "auto-acked");
        assert_eq!(AckState::Unseen.as_str(), "unseen");
        assert_eq!(AckState::Acked.as_str(), "acked");
    }

    #[test]
    fn display_names_are_cleaned() {
        assert_eq!(
            clean_display_name("  platform-infra  ").unwrap(),
            "platform-infra"
        );
        assert_eq!(
            clean_display_name(&"é".repeat(80)).unwrap().chars().count(),
            80
        );
        for bad in [
            "",
            " \t ",
            "a\nb",
            "a\u{7f}b",
            "[axl from x]",
            "x]",
            "rtl\u{202E}gnp",
            "zero\u{200B}width",
        ] {
            assert!(clean_display_name(bad).is_err(), "{bad:?}");
        }
        assert!(clean_display_name(&"x".repeat(81)).is_err());
    }

    #[test]
    fn task_enums_round_trip_as_text() {
        for s in [
            TaskStatus::Requested,
            TaskStatus::Open,
            TaskStatus::Planning,
            TaskStatus::Claimed,
            TaskStatus::Blocked,
            TaskStatus::Review,
            TaskStatus::Done,
            TaskStatus::Cancelled,
        ] {
            assert_eq!(s.as_str().parse::<TaskStatus>().unwrap(), s);
        }
        assert_eq!(
            TaskEventKind::LeaseExpiredTakeover.to_string(),
            "lease_expired_takeover"
        );
        for (k, text) in [
            (TaskEventKind::RequestCreated, "request_created"),
            (TaskEventKind::RequestApproved, "request_approved"),
            (TaskEventKind::RequestDeclined, "request_declined"),
        ] {
            assert_eq!(k.as_str(), text);
            assert_eq!(text.parse::<TaskEventKind>().unwrap(), k);
        }
        assert!("nope".parse::<TaskStatus>().is_err());
        for p in [
            PlanState::None,
            PlanState::Drafting,
            PlanState::Submitted,
            PlanState::ChangesRequested,
            PlanState::Approved,
        ] {
            assert_eq!(p.as_str().parse::<PlanState>().unwrap(), p);
        }
        assert_eq!(MessageKind::Plan.to_string(), "plan");
        for t in [TurnState::Unknown, TurnState::Busy, TurnState::Idle] {
            assert_eq!(t.as_str().parse::<TurnState>().unwrap(), t);
        }
        for (c, text) in [
            (WakeChannel::None, "none"),
            (WakeChannel::ClaudeSocket, "claude-socket"),
            (WakeChannel::ClaudeMonitor, "claude-monitor"),
            (WakeChannel::CodexAppServer, "codex-app-server"),
            (WakeChannel::OpencodeApi, "opencode-api"),
            (WakeChannel::CopilotUi, "copilot-ui"),
            (WakeChannel::Monitor, "monitor"),
            (WakeChannel::Gateway, "gateway"),
        ] {
            assert_eq!(c.as_str(), text);
            assert_eq!(text.parse::<WakeChannel>().unwrap(), c);
        }
        for k in [WakeKind::Wake, WakeKind::Headless] {
            assert_eq!(k.as_str().parse::<WakeKind>().unwrap(), k);
        }
        for t in [
            WakeTrigger::HumanPost,
            WakeTrigger::HumanReply,
            WakeTrigger::HumanDecision,
            WakeTrigger::StartNow,
            WakeTrigger::ChildOfSanctioned,
            WakeTrigger::RequestApproved,
            WakeTrigger::AutoStart,
            WakeTrigger::PeerPost,
            WakeTrigger::ChildClosed,
            WakeTrigger::Queue,
            WakeTrigger::ReviewActivity,
            WakeTrigger::CiFailing,
            WakeTrigger::BlockedClean,
            WakeTrigger::PrConflict,
            WakeTrigger::NewTask,
            WakeTrigger::DirectMessage,
            WakeTrigger::PeerMessage,
            WakeTrigger::DependencyReady,
            WakeTrigger::Dequeued,
            WakeTrigger::PrClosed,
        ] {
            assert_eq!(t.as_str().parse::<WakeTrigger>().unwrap(), t);
        }
        assert_eq!(
            WakeTrigger::ChildOfSanctioned.to_string(),
            "child_of_sanctioned"
        );
        for o in [
            WakeOutcome::Sent,
            WakeOutcome::Delivered,
            WakeOutcome::Claimed,
            WakeOutcome::Expired,
            WakeOutcome::Failed,
            WakeOutcome::Held,
            WakeOutcome::Refused,
            WakeOutcome::Skipped,
            WakeOutcome::Deferred,
        ] {
            assert_eq!(o.as_str().parse::<WakeOutcome>().unwrap(), o);
        }
    }

    #[test]
    fn ids_round_trip_through_display_and_from_str() {
        let id = TaskId::new();
        assert_eq!(id.to_string().parse::<TaskId>().unwrap(), id);
        assert!("not-a-uuid".parse::<AgentId>().is_err());
    }

    #[test]
    fn ids_are_uuid_v7() {
        assert_eq!(SessionId::new().as_uuid().get_version_num(), 7);
    }
}

// ---------------------------------------------------------------- session handoff
// docs/superpowers/specs/2026-12-01-session-handoff-design.md

id_type!(
    /// One session handoff (`session_handoffs`).
    HandoffId
);

/// Where a session handoff stands. `requested → composing → saved → resetting |
/// awaiting_clear → consumed`, or `cancelled` / `expired`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffState {
    /// Axle wants a handoff; the agent has not been asked yet.
    Requested,
    /// The agent was asked to write it.
    Composing,
    /// The agent saved the body; waiting for a safe point to reset.
    Saved,
    /// A pane driver was asked to clear the session in place.
    Resetting,
    /// The human was asked to type `/clear`.
    AwaitingClear,
    /// A fresh session received it at SessionStart.
    Consumed,
    Cancelled,
    /// The agent never saved it.
    Expired,
}

text_enum!(HandoffState {
    Requested => "requested",
    Composing => "composing",
    Saved => "saved",
    Resetting => "resetting",
    AwaitingClear => "awaiting_clear",
    Consumed => "consumed",
    Cancelled => "cancelled",
    Expired => "expired",
});

impl HandoffState {
    /// Every state, live ones first.
    pub const ALL: [HandoffState; 8] = [
        Self::Requested,
        Self::Composing,
        Self::Saved,
        Self::Resetting,
        Self::AwaitingClear,
        Self::Consumed,
        Self::Cancelled,
        Self::Expired,
    ];

    /// The states a session can hold at most one handoff in (the `session_handoffs_live`
    /// index).
    pub const LIVE: [HandoffState; 5] = [
        Self::Requested,
        Self::Composing,
        Self::Saved,
        Self::Resetting,
        Self::AwaitingClear,
    ];

    pub fn is_live(self) -> bool {
        Self::LIVE.contains(&self)
    }
}

/// What asked for a handoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffTrigger {
    /// The session's context reached `handoff.context_percent`.
    Context,
    /// The session finished a task and holds no other.
    TaskDone,
    /// The owner pressed Hand off.
    Human,
}

text_enum!(HandoffTrigger {
    Context => "context",
    TaskDone => "task_done",
    Human => "human",
});

/// Who asked for a handoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffBy {
    Axle,
    Human,
}

text_enum!(HandoffBy {
    Axle => "axle",
    Human => "human",
});

/// Why an agent started a handoff itself, without Axle asking (`session_handoff`'s `reason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffOrigin {
    /// Its user asked for one in the session.
    User,
    /// Its context was full.
    Context,
}

text_enum!(HandoffOrigin {
    User => "user",
    Context => "context",
});

/// A terminal multiplexer that can clear a session in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneDriver {
    Herdr,
    Tmux,
}

text_enum!(PaneDriver {
    Herdr => "herdr",
    Tmux => "tmux",
});

/// How a saved handoff's session is reset: by a pane driver, or by the human typing
/// `/clear`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResetMode {
    Driver,
    Human,
}

text_enum!(ResetMode {
    Driver => "driver",
    Human => "human",
});

#[cfg(test)]
mod handoff_tests {
    use super::*;

    #[test]
    fn unknown_task_event_kind_round_trips() {
        let k = TaskEventKind::from_stored("from_the_future");
        assert_eq!(k, TaskEventKind::Unknown("from_the_future"));
        assert_eq!(k.as_str(), "from_the_future");
        assert!(std::ptr::eq(
            k.as_str(),
            TaskEventKind::from_stored("from_the_future").as_str()
        ));
        assert!("from_the_future".parse::<TaskEventKind>().is_err());
        assert_eq!(
            TaskEventKind::from_stored("claimed"),
            TaskEventKind::Claimed
        );
        let json = serde_json::to_value(k).unwrap();
        assert_eq!(json, serde_json::json!("from_the_future"));
        assert_eq!(serde_json::from_value::<TaskEventKind>(json).unwrap(), k);
        assert_eq!(
            serde_json::to_value(TaskEventKind::LeaseExpiredTakeover).unwrap(),
            serde_json::json!("lease_expired_takeover")
        );
    }

    #[test]
    fn handoff_enums_round_trip() {
        for s in [
            HandoffState::Requested,
            HandoffState::Composing,
            HandoffState::Saved,
            HandoffState::Resetting,
            HandoffState::AwaitingClear,
            HandoffState::Consumed,
            HandoffState::Cancelled,
            HandoffState::Expired,
        ] {
            assert_eq!(s.as_str().parse::<HandoffState>(), Ok(s));
            assert_eq!(s.is_live(), HandoffState::LIVE.contains(&s));
        }
        for t in [
            HandoffTrigger::Context,
            HandoffTrigger::TaskDone,
            HandoffTrigger::Human,
        ] {
            assert_eq!(t.as_str().parse::<HandoffTrigger>(), Ok(t));
        }
        for b in [HandoffBy::Axle, HandoffBy::Human] {
            assert_eq!(b.as_str().parse::<HandoffBy>(), Ok(b));
        }
        for o in [HandoffOrigin::User, HandoffOrigin::Context] {
            assert_eq!(o.as_str().parse::<HandoffOrigin>(), Ok(o));
        }
        for d in [PaneDriver::Herdr, PaneDriver::Tmux] {
            assert_eq!(d.as_str().parse::<PaneDriver>(), Ok(d));
        }
        for m in [ResetMode::Driver, ResetMode::Human] {
            assert_eq!(m.as_str().parse::<ResetMode>(), Ok(m));
        }
        assert_eq!(HandoffState::AwaitingClear.as_str(), "awaiting_clear");
        assert_eq!(HandoffTrigger::TaskDone.as_str(), "task_done");
        assert!("screen".parse::<PaneDriver>().is_err());
        assert_eq!(TaskEventKind::HandedOff.as_str(), "handed_off");
        assert_eq!(TaskEventKind::NeedsYouHidden.as_str(), "needs_you_hidden");
        assert_eq!(
            TaskEventKind::NeedsYouRestored.as_str(),
            "needs_you_restored"
        );
        assert_eq!(WakeTrigger::HandoffCompose.as_str(), "handoff_compose");
        assert_eq!(WakeTrigger::HandoffContinue.as_str(), "handoff_continue");
        assert_eq!(
            "handoff_continue".parse::<WakeTrigger>(),
            Ok(WakeTrigger::HandoffContinue)
        );
    }

    #[test]
    fn priority_round_trips() {
        for (p, text) in [
            (Priority::Low, "low"),
            (Priority::Normal, "normal"),
            (Priority::High, "high"),
            (Priority::Urgent, "urgent"),
        ] {
            assert_eq!(p.as_str(), text);
            assert_eq!(text.parse::<Priority>().unwrap(), p);
        }
        assert!("P1".parse::<Priority>().is_err());
        assert_eq!(Priority::default(), Priority::Normal);
        assert_eq!(
            Priority::ALL,
            [
                Priority::Low,
                Priority::Normal,
                Priority::High,
                Priority::Urgent
            ]
        );
    }

    #[test]
    fn priority_rank_orders() {
        assert_eq!(Priority::Low.rank(), 0);
        assert_eq!(Priority::Normal.rank(), 1);
        assert_eq!(Priority::High.rank(), 2);
        assert_eq!(Priority::Urgent.rank(), 3);
    }

    #[test]
    fn priority_labels() {
        assert_eq!(Priority::Normal.label(), None);
        assert_eq!(Priority::Urgent.label(), Some("urgent priority"));
        assert_eq!(Priority::High.label(), Some("high priority"));
        assert_eq!(Priority::Low.label(), Some("low priority"));
    }

    #[test]
    fn priority_changed_kind_round_trips() {
        assert_eq!(TaskEventKind::PriorityChanged.as_str(), "priority_changed");
        assert_eq!(
            "priority_changed".parse::<TaskEventKind>(),
            Ok(TaskEventKind::PriorityChanged)
        );
    }

    #[test]
    fn every_trigger_is_listed() {
        // Adding a variant fails to compile here until it is listed in `WakeTrigger::ALL`.
        for t in WakeTrigger::ALL {
            match t {
                WakeTrigger::HumanPost => {}
                WakeTrigger::HumanReply => {}
                WakeTrigger::HumanDecision => {}
                WakeTrigger::StartNow => {}
                WakeTrigger::ChildOfSanctioned => {}
                WakeTrigger::RequestApproved => {}
                WakeTrigger::AutoStart => {}
                WakeTrigger::PeerPost => {}
                WakeTrigger::ChildClosed => {}
                WakeTrigger::Queue => {}
                WakeTrigger::ReviewActivity => {}
                WakeTrigger::CiFailing => {}
                WakeTrigger::BlockedClean => {}
                WakeTrigger::PrConflict => {}
                WakeTrigger::Restack => {}
                WakeTrigger::AutonomyResume => {}
                WakeTrigger::AutonomyPickup => {}
                WakeTrigger::AutonomyChain => {}
                WakeTrigger::HandoffCompose => {}
                WakeTrigger::HandoffContinue => {}
                WakeTrigger::NewTask => {}
                WakeTrigger::DirectMessage => {}
                WakeTrigger::PeerMessage => {}
                WakeTrigger::DependencyReady => {}
                WakeTrigger::Dequeued => {}
                WakeTrigger::PrClosed => {}
                WakeTrigger::LimitResetContinue => {}
                WakeTrigger::ForceWake => {}
            }
        }
        assert_eq!(WakeTrigger::ALL.len(), 28);
    }
}
