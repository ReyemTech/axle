//! Task sizing and agent fit: the service rules every surface (MCP, `/v1`, UI, autonomous
//! pickup) shares (spec `docs/superpowers/specs/task-sizing-and-routing.md`).
//!
//! - **Estimates.** A task's size is an advisory `XS`..`XL` planning label, `M` when the
//!   creator gives none. Creation may carry a rationale (kept in the `created` event); a
//!   later revision needs one, may be made by the human or the task's creating agent, and
//!   appends an `estimate_revised` event in the same transaction as the change.
//! - **Requirements.** Explicit capability identifiers, validated and bounded. Editing them
//!   follows `TaskService::edit`'s rule (the creating agent or the session holding the task),
//!   and the human may edit any open task. Each change appends `requirements_changed`.
//! - **Hard gate.** A requirement fails only when the claimant's declared profile says
//!   `incapable`; unknown or undeclared passes. The gate is part of the store's guarded
//!   claim (`store::incapable_requirements`, read in the claim's transaction, and the same
//!   rule as SQL in `claim_next_task` / `claimable_tasks`), so a stale ranking can never
//!   bypass it and no existing claim guard is loosened.
//! - **Profiles.** Declared by the agent itself or by the human, never probed. Reading the
//!   full profile (with notes) is limited to the same two.
//! - **Fit.** Advisory ranking among tasks that already pass every hard gate
//!   (`rank_tasks`). Explanations are built from requirement identifiers and declared states
//!   only, so a profile note can never appear in one.

use std::cmp::Ordering;
use std::sync::Arc;

use time::OffsetDateTime;
use uuid::Uuid;

use crate::clock::Clock;
use crate::domain::{
    Actor, AgentId, Priority, ProjectId, Task, TaskEvent, TaskEventKind, TaskId, TaskStatus,
    TokenId,
};
use crate::events::EventBus;
use crate::service::announce::Notifier;
use crate::service::identity::Resolved;
use crate::service::task_fit::{
    FIT_AGE_STEP, FIT_MAX_AGE_BONUS, Fit, FitBucket, RequirementMatch, aged_score, capability_fit,
};
use crate::service::tasks::{Caller, TaskError};
use crate::store::{
    CAPABILITY_ID_MAX, CAPABILITY_LIST_MAX, CapabilityEntry, CapabilityId, CapabilityProfile,
    CapabilityState, Claimant, RequirementsOutcome, RequirementsRequest, ReviseTaskEstimateRequest,
    Store, StoreError, TaskRequirements, TaskSize, incapable_requirements,
};

/// Longest estimate rationale, in characters.
pub const RATIONALE_MAX: usize = 500;
/// Longest note on one profile entry, in characters.
pub const NOTE_MAX: usize = 500;
/// The first page `SizingService::recommend` reads; when the project has more claimable
/// tasks it reads them all (fit must rank the whole eligible set, never a truncated one).
pub const RECOMMEND_FIRST_PAGE: u32 = 200;

const _: () = assert!(CAPABILITY_ID_MAX == 64 && CAPABILITY_LIST_MAX == 64);

#[derive(Debug, thiserror::Error)]
pub enum SizingError {
    /// A value outside its allowed set or bounds; nothing was written.
    #[error("invalid {field}: {reason}")]
    Invalid {
        field: &'static str,
        reason: &'static str,
    },
    #[error("an estimate revision needs a rationale")]
    RationaleRequired,
    #[error("the task is already sized {}", size_str(*.0))]
    SizeUnchanged(TaskSize),
    #[error("only the human or the agent that created the task may revise its estimate")]
    NotEstimator,
    #[error("not the owner of this task")]
    NotOwner,
    #[error("only the agent itself or the human may read or change its capability profile")]
    NotProfileOwner,
    #[error("task not found")]
    TaskNotFound,
    #[error("agent not found")]
    AgentNotFound,
    #[error("the task is {0}")]
    Closed(TaskStatus),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl From<SizingError> for TaskError {
    fn from(e: SizingError) -> Self {
        match e {
            SizingError::Invalid { field, reason } => TaskError::InvalidField { field, reason },
            SizingError::RationaleRequired => TaskError::InvalidField {
                field: "rationale",
                reason: "an estimate revision needs a rationale",
            },
            SizingError::SizeUnchanged(_) => TaskError::NothingToUpdate,
            SizingError::NotEstimator | SizingError::NotOwner | SizingError::NotProfileOwner => {
                TaskError::NotOwner
            }
            SizingError::TaskNotFound | SizingError::AgentNotFound => TaskError::NotFound,
            SizingError::Closed(s) => TaskError::Closed(s),
            SizingError::Store(e) => TaskError::Store(e),
        }
    }
}

// ---- validation -------------------------------------------------------------------------

/// The wire spelling of a size (`XS`, `S`, `M`, `L`, `XL`).
pub fn size_str(size: TaskSize) -> &'static str {
    match size {
        TaskSize::Xs => "XS",
        TaskSize::S => "S",
        TaskSize::M => "M",
        TaskSize::L => "L",
        TaskSize::Xl => "XL",
    }
}

/// Parses a size, ignoring ASCII case. Anything else is refused, never coerced to `M`.
pub fn parse_size(raw: &str) -> Result<TaskSize, SizingError> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "XS" => Ok(TaskSize::Xs),
        "S" => Ok(TaskSize::S),
        "M" => Ok(TaskSize::M),
        "L" => Ok(TaskSize::L),
        "XL" => Ok(TaskSize::Xl),
        _ => Err(SizingError::Invalid {
            field: "size",
            reason: "expected one of XS, S, M, L, XL",
        }),
    }
}

/// A rationale, trimmed. Blank is `RationaleRequired`; longer than `RATIONALE_MAX`
/// characters, or with control characters other than newline and tab, is refused.
pub fn check_rationale(raw: &str) -> Result<String, SizingError> {
    let text = raw.trim();
    if text.is_empty() {
        return Err(SizingError::RationaleRequired);
    }
    check_text("rationale", text, RATIONALE_MAX)?;
    Ok(text.to_owned())
}

fn check_text(field: &'static str, text: &str, max: usize) -> Result<(), SizingError> {
    if text.chars().count() > max {
        return Err(SizingError::Invalid {
            field,
            reason: "at most 500 characters",
        });
    }
    if text
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err(SizingError::Invalid {
            field,
            reason: "control characters are not allowed",
        });
    }
    Ok(())
}

const CAPABILITY_RULE: &str = "a capability is 1-64 characters of a-z, 0-9, '.', '_' or '-', \
                               starting with a letter or digit";

fn parse_capability(field: &'static str, raw: &str) -> Result<CapabilityId, SizingError> {
    CapabilityId::parse(raw).map_err(|_| SizingError::Invalid {
        field,
        reason: CAPABILITY_RULE,
    })
}

/// Explicit requirements: at most `CAPABILITY_LIST_MAX` valid identifiers; repeats count once
/// and the list is stored sorted.
pub fn parse_requirements(raw: &[String]) -> Result<TaskRequirements, SizingError> {
    if raw.len() > CAPABILITY_LIST_MAX {
        return Err(SizingError::Invalid {
            field: "requirements",
            reason: "at most 64 capabilities",
        });
    }
    for value in raw {
        parse_capability("requirements", value)?;
    }
    TaskRequirements::parse(raw).map_err(|reason| SizingError::Invalid {
        field: "requirements",
        reason,
    })
}

/// A new task's estimate, as a caller gives it (`NewTask::estimate`). Everything is
/// optional: a legacy caller gets `M`, no rationale and no requirements.
#[derive(Debug, Clone, Default)]
pub struct NewEstimate {
    pub size: Option<TaskSize>,
    /// Why this size; recommended for `L` and `XL`. Kept in the `created` event.
    pub rationale: Option<String>,
    /// Capability identifiers, validated by `check`.
    pub requirements: Vec<String>,
}

impl NewEstimate {
    /// Validates every field, returning the estimate in its stored form (rationale trimmed,
    /// blank read as none). `TaskService` runs this for every create path before writing.
    pub fn check(&self) -> Result<NewEstimate, SizingError> {
        let rationale = match self.rationale.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(text) => Some(check_rationale(text)?),
        };
        let requirements = parse_requirements(&self.requirements)?;
        Ok(NewEstimate {
            size: self.size,
            rationale,
            requirements: requirements
                .as_slice()
                .iter()
                .map(|id| id.as_str().to_owned())
                .collect(),
        })
    }

    /// The size the task is written with.
    pub fn size_or_default(&self) -> TaskSize {
        self.size.unwrap_or_default()
    }

    /// The requirements the task is written with. Only meaningful after `check` (an invalid
    /// list reads as none rather than failing a write that was already validated).
    pub fn checked_requirements(&self) -> TaskRequirements {
        TaskRequirements::parse(&self.requirements).unwrap_or_default()
    }

    /// The `created` event payload recording the estimate: its size, whether the creator
    /// gave it (`estimate_source`: `creator`, or `default` for `M` by omission) and the
    /// rationale. `None` for a legacy create that gave nothing.
    pub fn created_payload(&self) -> Option<serde_json::Value> {
        if self.size.is_none() && self.rationale.is_none() && self.requirements.is_empty() {
            return None;
        }
        Some(serde_json::json!({
            "size": size_str(self.size_or_default()),
            "estimate_source": if self.size.is_some() { "creator" } else { "default" },
            "estimate_rationale": self.rationale,
        }))
    }
}

/// Parses a capability state (`capable`, `incapable`, `unknown`, ignoring ASCII case).
pub fn parse_state(raw: &str) -> Result<CapabilityState, SizingError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "capable" => Ok(CapabilityState::Capable),
        "incapable" => Ok(CapabilityState::Incapable),
        "unknown" => Ok(CapabilityState::Unknown),
        _ => Err(SizingError::Invalid {
            field: "state",
            reason: "expected capable, incapable or unknown",
        }),
    }
}

/// One profile entry as a caller gives it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProfileEntryInput {
    pub capability: String,
    pub state: String,
    pub note: Option<String>,
}

/// A whole declared profile: at most `CAPABILITY_LIST_MAX` entries, each identifier once,
/// notes at most `NOTE_MAX` characters. An `unknown` entry without a note is the same as no
/// entry and is dropped.
pub fn parse_profile(entries: &[ProfileEntryInput]) -> Result<CapabilityProfile, SizingError> {
    if entries.len() > CAPABILITY_LIST_MAX {
        return Err(SizingError::Invalid {
            field: "capabilities",
            reason: "at most 64 capabilities",
        });
    }
    let mut profile = CapabilityProfile::default();
    let mut seen = std::collections::BTreeSet::new();
    for entry in entries {
        let id = parse_capability("capabilities", entry.capability.trim())?;
        let state = parse_state(&entry.state)?;
        let note = match entry.note.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(text) => {
                check_text("note", text, NOTE_MAX)?;
                Some(text.to_owned())
            }
        };
        if !seen.insert(id.clone()) {
            return Err(SizingError::Invalid {
                field: "capabilities",
                reason: "each capability may be listed once",
            });
        }
        if state != CapabilityState::Unknown || note.is_some() {
            profile.0.insert(id, CapabilityEntry { state, note });
        }
    }
    Ok(profile)
}

// ---- fit ---------------------------------------------------------------------------------

/// The routing reason category of a fit, safe to show to anyone who can see the task.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum FitCategory {
    /// The task declares no requirements: neutral fit.
    NoRequirements,
    /// Every requirement is declared capable.
    Match,
    /// Some requirements are capable, the rest unknown.
    Partial,
    /// No requirement is declared either way.
    Unknown,
    /// At least one requirement is declared incapable: the hard gate fails.
    Incapable,
}

impl FitCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            FitCategory::NoRequirements => "no_requirements",
            FitCategory::Match => "match",
            FitCategory::Partial => "partial",
            FitCategory::Unknown => "unknown",
            FitCategory::Incapable => "incapable",
        }
    }
}

/// Why a task fits an agent as it does. Built from the task's requirement identifiers and
/// the declared states alone: it has no field a profile note could reach.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct FitExplanation {
    pub category: FitCategory,
    /// Requirements declared capable.
    pub matched: Vec<CapabilityId>,
    /// Requirements not declared (or declared unknown): eligible, no positive credit.
    pub unknown: Vec<CapabilityId>,
    /// Requirements declared incapable: each fails the hard gate.
    pub incapable: Vec<CapabilityId>,
}

impl FitExplanation {
    /// One line, e.g. "matches 1 of 2 requirements; unknown: git".
    pub fn summary(&self) -> String {
        let ids = |list: &[CapabilityId]| {
            list.iter()
                .map(CapabilityId::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        };
        let total = self.matched.len() + self.unknown.len() + self.incapable.len();
        match self.category {
            FitCategory::NoRequirements => "no capability requirements".to_owned(),
            FitCategory::Match => format!("matches all {total} requirements"),
            FitCategory::Partial => format!(
                "matches {} of {total} requirements; unknown: {}",
                self.matched.len(),
                ids(&self.unknown)
            ),
            FitCategory::Unknown => format!("unknown fit: {}", ids(&self.unknown)),
            FitCategory::Incapable => {
                format!("declared incapable of: {}", ids(&self.incapable))
            }
        }
    }
}

/// The fit of `requirements` for `profile` (`task_fit::capability_fit`) and its explanation.
pub fn explain(
    requirements: &TaskRequirements,
    profile: &CapabilityProfile,
) -> (Fit, FitExplanation) {
    let fit = capability_fit(requirements, &profile.states());
    let mut explanation = FitExplanation {
        category: FitCategory::NoRequirements,
        matched: Vec::new(),
        unknown: Vec::new(),
        incapable: Vec::new(),
    };
    for id in requirements.as_slice() {
        match profile.state(id) {
            CapabilityState::Capable => explanation.matched.push(id.clone()),
            CapabilityState::Unknown => explanation.unknown.push(id.clone()),
            CapabilityState::Incapable => explanation.incapable.push(id.clone()),
        }
    }
    explanation.category = if requirements.is_empty() {
        FitCategory::NoRequirements
    } else if fit.match_state == RequirementMatch::Incapable {
        FitCategory::Incapable
    } else {
        match fit.bucket {
            FitBucket::Match => FitCategory::Match,
            FitBucket::Partial => FitCategory::Partial,
            FitBucket::Unknown => FitCategory::Unknown,
        }
    };
    (fit, explanation)
}

/// Whether a task of fit `fit` created at `created_at` shows in the ordinary (not show-all)
/// view at `now`: every fit but `unknown` does, and an unknown-fit task does once it has
/// aged the full bonus (`FIT_MAX_AGE_BONUS` steps of `FIT_AGE_STEP`, four days), so fit can
/// never keep an eligible task out of the ordinary view for good.
pub fn in_ordinary_view(fit: Fit, created_at: OffsetDateTime, now: OffsetDateTime) -> bool {
    fit.match_state != RequirementMatch::Incapable
        && (fit.bucket != FitBucket::Unknown
            || now - created_at >= FIT_AGE_STEP * i32::from(FIT_MAX_AGE_BONUS))
}

/// One ranked task.
#[derive(Debug, Clone, PartialEq)]
pub struct RankedTask {
    pub task: Task,
    pub fit: Fit,
    /// The fit score with its age bonus (`task_fit::aged_score`), what the order uses.
    pub aged_score: u8,
    pub explanation: FitExplanation,
}

/// Candidates in fit order, and what the ordinary view left out.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FitView {
    pub tasks: Vec<RankedTask>,
    /// Eligible tasks the ordinary view hid as lower-fit (all `FitCategory::Unknown`, not yet
    /// aged in). Zero with `show_all`. A surface says how many and offers show-all.
    pub hidden_unknown: usize,
    /// Candidates dropped because the profile declares one of their requirements incapable:
    /// the hard gate, so show-all does not bring them back (the claim would refuse them).
    pub incapable: usize,
    pub show_all: bool,
    /// How many tasks the view listed before `SizingService::recommend` cut it to its
    /// `limit` (`tasks.len()` when nothing was cut).
    pub listed: usize,
}

fn priority_order(p: Priority) -> u8 {
    match p {
        Priority::Low => 0,
        Priority::Normal => 1,
        Priority::High => 2,
        Priority::Urgent => 3,
    }
}

/// The fit order, total and deterministic for the same tasks, profile and `now`:
/// 1. higher aged fit score (`task_fit::aged_score`) first;
/// 2. then higher priority;
/// 3. then the human's manual rank (`Task::rank`), ranked before unranked, lowest first;
/// 4. then older `created_at` first;
/// 5. then task id ascending.
///
/// Ties after 1 follow `claim_next`'s own order (priority, rank, age, id).
pub fn compare(a: &RankedTask, b: &RankedTask) -> Ordering {
    b.aged_score
        .cmp(&a.aged_score)
        .then_with(|| priority_order(b.task.priority).cmp(&priority_order(a.task.priority)))
        .then_with(|| match (&a.task.rank, &b.task.rank) {
            (Some(x), Some(y)) => x.cmp(y),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        })
        .then_with(|| a.task.created_at.cmp(&b.task.created_at))
        .then_with(|| a.task.id.as_uuid().cmp(&b.task.id.as_uuid()))
}

/// Ranks `candidates` (tasks that already pass every other hard gate for the agent whose
/// profile this is) by fit. Explicitly incapable ones are dropped (and counted); with
/// `show_all` every other candidate is listed, otherwise unknown-fit ones that have not aged
/// in are hidden (and counted). Ranking never grants access: claiming still goes through
/// the store's guarded claim.
pub fn rank_tasks(
    profile: &CapabilityProfile,
    candidates: Vec<Task>,
    show_all: bool,
    now: OffsetDateTime,
) -> FitView {
    let mut view = FitView {
        show_all,
        ..FitView::default()
    };
    for task in candidates {
        let (fit, explanation) = explain(&task.requirements, profile);
        if fit.match_state == RequirementMatch::Incapable {
            view.incapable += 1;
            continue;
        }
        if !show_all && !in_ordinary_view(fit, task.created_at, now) {
            view.hidden_unknown += 1;
            continue;
        }
        let aged = aged_score(fit, task.created_at, now);
        view.tasks.push(RankedTask {
            task,
            fit,
            aged_score: aged,
            explanation,
        });
    }
    view.tasks.sort_by(compare);
    view.listed = view.tasks.len();
    view
}

// ---- the service -------------------------------------------------------------------------

/// Estimates, requirements, declared profiles and fit, over the store.
pub struct SizingService {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    events: Option<EventBus>,
    engine_host: String,
}

impl SizingService {
    pub fn new(store: Arc<dyn Store>, clock: Arc<dyn Clock>) -> Self {
        Self {
            store,
            clock,
            events: None,
            engine_host: String::new(),
        }
    }

    /// Publishes task changes on `bus` (as `TaskService` does; `engine_host` is the
    /// delivery engine's forge host, `TaskService::from_config`'s).
    pub fn with_events(mut self, bus: EventBus, engine_host: String) -> Self {
        self.events = Some(bus);
        self.engine_host = engine_host;
        self
    }

    fn notifier(&self) -> Notifier {
        Notifier::new(
            self.store.clone(),
            self.clock.clone(),
            self.events.clone(),
            self.engine_host.clone(),
        )
    }

    fn event(&self, task: TaskId, by: Caller<'_>, kind: TaskEventKind) -> TaskEvent {
        TaskEvent {
            id: Uuid::now_v7(),
            task_id: task,
            at: self.clock.now(),
            actor: actor(by),
            kind,
            note: None,
            payload: None,
        }
    }

    /// Revises task `id`'s estimate to `size`, with a required `rationale`. Allowed for the
    /// human and for the agent that created the task, on a task that is not `done` or
    /// `cancelled`. The same size is refused (`SizeUnchanged`), as is a blank rationale,
    /// before anything is written. The store changes the size and appends the
    /// `estimate_revised` event (previous and new size, actor, time, rationale) in one
    /// transaction.
    pub async fn revise_estimate(
        &self,
        by: Caller<'_>,
        id: TaskId,
        size: TaskSize,
        rationale: &str,
    ) -> Result<Task, SizingError> {
        let rationale = check_rationale(rationale)?;
        let task = self.task(id).await?;
        if let Caller::Agent(r) = by
            && !matches!(task.created_by, Actor::Agent(a, _) if a == r.agent.id)
        {
            return Err(SizingError::NotEstimator);
        }
        if matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled) {
            return Err(SizingError::Closed(task.status));
        }
        if task.size == size {
            return Err(SizingError::SizeUnchanged(size));
        }
        let req = ReviseTaskEstimateRequest {
            task: id,
            size,
            rationale,
            event: self.event(id, by, TaskEventKind::EstimateRevised),
            token: token(by),
        };
        match self.store.revise_task_estimate(&req).await? {
            Some(task) => {
                self.notifier()
                    .changed(&task, TaskEventKind::EstimateRevised)
                    .await;
                Ok(task)
            }
            // The store's guarded update writes nothing for a missing, closed or unchanged
            // task: one of those happened since the read above.
            None => match self.store.get_task(id).await? {
                None => Err(SizingError::TaskNotFound),
                Some(t) if matches!(t.status, TaskStatus::Done | TaskStatus::Cancelled) => {
                    Err(SizingError::Closed(t.status))
                }
                Some(_) => Err(SizingError::SizeUnchanged(size)),
            },
        }
    }

    /// Replaces task `id`'s explicit requirements. The human may on any open task; an agent
    /// as its creator or as the session holding it (`TaskService::edit`'s rule), which the
    /// store's guarded write re-checks. The same list returns the task unchanged.
    pub async fn set_requirements(
        &self,
        by: Caller<'_>,
        id: TaskId,
        requirements: &[String],
    ) -> Result<Task, SizingError> {
        let requirements = parse_requirements(requirements)?;
        let req = RequirementsRequest {
            task: id,
            requirements,
            editor: match by {
                Caller::Agent(r) => Some((r.agent.id, r.session.id)),
                Caller::Human => None,
            },
            token: token(by),
            event: self.event(id, by, TaskEventKind::RequirementsChanged),
        };
        match self.store.set_task_requirements(&req).await? {
            RequirementsOutcome::Changed(task) => {
                self.notifier()
                    .changed(&task, TaskEventKind::RequirementsChanged)
                    .await;
                Ok(task)
            }
            RequirementsOutcome::Unchanged(task) => Ok(task),
            RequirementsOutcome::NotFound => Err(SizingError::TaskNotFound),
            RequirementsOutcome::Refused => {
                let task = self.task(id).await?;
                Err(
                    if matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled) {
                        SizingError::Closed(task.status)
                    } else {
                        SizingError::NotOwner
                    },
                )
            }
        }
    }

    /// Agent `agent`'s whole declared profile, notes included: for the agent itself and the
    /// human only. Anyone else is refused before the agent is looked up.
    pub async fn profile(
        &self,
        by: Caller<'_>,
        agent: AgentId,
    ) -> Result<CapabilityProfile, SizingError> {
        let agent = self.profile_target(by, agent).await?;
        self.store
            .agent_capabilities(agent)
            .await?
            .ok_or(SizingError::AgentNotFound)
    }

    /// Replaces agent `agent`'s declared profile with `entries` (validated by
    /// `parse_profile`): for the agent itself and the human only. Returns the stored profile.
    pub async fn set_profile(
        &self,
        by: Caller<'_>,
        agent: AgentId,
        entries: &[ProfileEntryInput],
    ) -> Result<CapabilityProfile, SizingError> {
        let agent = self.profile_target(by, agent).await?;
        let profile = parse_profile(entries)?;
        if !self.store.set_agent_capabilities(agent, &profile).await? {
            return Err(SizingError::AgentNotFound);
        }
        Ok(profile)
    }

    /// Authorizes a profile read or write and resolves the agent (a merged-away agent
    /// resolves to the one it moved into, as `Store::get_agent` does).
    async fn profile_target(&self, by: Caller<'_>, agent: AgentId) -> Result<AgentId, SizingError> {
        if let Caller::Agent(r) = by
            && r.agent.id != agent
        {
            return Err(SizingError::NotProfileOwner);
        }
        Ok(self
            .store
            .get_agent(agent)
            .await?
            .ok_or(SizingError::AgentNotFound)?
            .id)
    }

    /// The profile fit is computed with. A read failure falls back to an empty profile
    /// (unknown everywhere): fit is advisory, and the claim still applies the hard gate
    /// from the stored profile (spec "Failure modes").
    async fn fit_profile(&self, agent: AgentId) -> CapabilityProfile {
        match self.store.agent_capabilities(agent).await {
            Ok(profile) => profile.unwrap_or_default(),
            Err(e) => {
                eprintln!("axl: capability profile of agent {agent} unavailable: {e}");
                CapabilityProfile::default()
            }
        }
    }

    /// Ranks `candidates` for `agent` (see `rank_tasks`). The caller passes tasks that
    /// already pass every other hard gate.
    pub async fn rank_for(&self, agent: AgentId, candidates: Vec<Task>, show_all: bool) -> FitView {
        let profile = self.fit_profile(agent).await;
        rank_tasks(&profile, candidates, show_all, self.clock.now())
    }

    /// What `caller` could claim in `project`, in fit order, at most `limit`: every claimable
    /// task (`Store::claimable_tasks`, every claim gate including the requirement gate),
    /// ranked by `rank_for`, then cut to `limit`. Ranking sees the whole eligible set, so a
    /// well-fitting task far down the priority order is never cut before it is ranked. Read
    /// only.
    pub async fn recommend(
        &self,
        caller: &Resolved,
        project: ProjectId,
        limit: usize,
        show_all: bool,
    ) -> Result<FitView, SizingError> {
        let claimant = Claimant {
            agent: caller.agent.id,
            session: caller.session.id,
            token: caller.session.token_id,
            project: caller.agent.project_id,
            harness: caller.agent.harness.clone(),
            host: caller.agent.host.clone(),
        };
        let now = self.clock.now();
        let mut claimable = self
            .store
            .claimable_tasks(project, &claimant, now, RECOMMEND_FIRST_PAGE)
            .await?;
        if claimable.total > claimable.tasks.len() as u64 {
            let all = u32::try_from(claimable.total).unwrap_or(u32::MAX);
            claimable = self
                .store
                .claimable_tasks(project, &claimant, now, all)
                .await?;
        }
        let mut view = self
            .rank_for(caller.agent.id, claimable.tasks, show_all)
            .await;
        view.listed = view.tasks.len();
        view.tasks.truncate(limit);
        Ok(view)
    }

    /// The requirements of task `id` that `agent` declares incapable: why the claim's
    /// requirement gate refuses it (empty when it passes). For explaining a refused claim.
    pub async fn unmet_requirements(
        &self,
        agent: AgentId,
        id: TaskId,
    ) -> Result<Vec<CapabilityId>, SizingError> {
        let task = self.task(id).await?;
        let profile = self
            .store
            .agent_capabilities(agent)
            .await?
            .unwrap_or_default();
        Ok(incapable_requirements(&task.requirements, &profile))
    }

    async fn task(&self, id: TaskId) -> Result<Task, SizingError> {
        self.store
            .get_task(id)
            .await?
            .ok_or(SizingError::TaskNotFound)
    }
}

fn actor(by: Caller<'_>) -> Actor {
    match by {
        Caller::Agent(r) => Actor::Agent(r.agent.id, r.session.id),
        Caller::Human => Actor::Human,
    }
}

fn token(by: Caller<'_>) -> Option<TokenId> {
    match by {
        Caller::Agent(r) => Some(r.session.token_id),
        Caller::Human => None,
    }
}
