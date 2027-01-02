//! The human's actions (spec §12): every POST has passed the session's CSRF check in
//! `require_session`, runs one service call as `Actor::Human` (which records a task event or
//! a message and publishes it like an agent's write) and answers with a 303 back to a page.

use axum::Extension;
use axum::Form;
use axum::extract::{Path, RawForm, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::SessionCtx;
use super::task_page::{LinkForm, TaskQuery, render_task_page, render_task_page_with};
use super::views::{UiError, UiResult};
use crate::domain::Adoption;
use crate::domain::{
    Actor, Address, DeliveryStage, Importance, LinkKind, MessageId, Priority, ProjectId, ScopeId,
    Task, TaskId, TokenId, clean_display_name,
};
use crate::http::AppState;
use crate::service::auth::AuthError;
use crate::service::delivery::DeliveryError;
use crate::service::messages::{MessageError, NewMessage};
use crate::service::tasks::{Caller, DoneScope, TaskError};
use crate::store::StoreError;

fn see_other(to: &str) -> Response {
    Redirect::to(to).into_response()
}

pub(crate) fn message_error(e: MessageError) -> UiError {
    match e {
        MessageError::BodyTooLarge { limit } => {
            UiError::Invalid(format!("The message is over {limit} bytes."))
        }
        e @ MessageError::TooLong { .. } => UiError::Invalid(capitalise(&e.to_string())),
        MessageError::NotFound(what) => UiError::Invalid(format!("That {what} does not exist.")),
        MessageError::RequestChanged => {
            UiError::Conflict("Nothing was done: this request changed — review it again.".into())
        }
        MessageError::AlreadySettled => {
            UiError::Conflict("Nothing was done: that question is already settled.".into())
        }
        e @ (MessageError::MismatchedReply
        | MessageError::BadOptions(_)
        | MessageError::OptionsNeedHuman
        | MessageError::TaskNeedsHuman
        | MessageError::BadSettle(_)) => UiError::Invalid(capitalise(&e.to_string())),
        MessageError::Store(e) => e.into(),
    }
}

pub(crate) fn task_error(e: TaskError) -> UiError {
    match e {
        TaskError::NotFound => UiError::NotFound("No such task."),
        TaskError::Message(e) => message_error(e),
        TaskError::Store(e) => e.into(),
        e @ (TaskError::InvalidTransition { .. }
        | TaskError::Closed(_)
        | TaskError::NotOwner
        | TaskError::LeaseLost
        | TaskError::PlanNotApproved(_)
        | TaskError::NotPlanning(_)
        | TaskError::NoPlanToReview(_)
        | TaskError::PlanChanged
        | TaskError::SpecChangeStale
        | TaskError::DuplicateOfDone
        | TaskError::TooManyLinks(_)
        | TaskError::RequestChanged
        | TaskError::Blocked { .. }
        | TaskError::ReservedByFleet { .. }
        | TaskError::OverLimit(_)
        | TaskError::ParentChanged
        | TaskError::ReleaseRefused
        | TaskError::Unchecked(_)
        | TaskError::PushChanged
        | TaskError::SpecsPending(_)
        | TaskError::BlockHasLiveDelegation
        | TaskError::BlockHasOpenPr
        | TaskError::TaskChanged) => UiError::Conflict(capitalise(&e.to_string())),
        e @ (TaskError::SelfLink
        | TaskError::BlockCycle(_)
        | TaskError::UnknownLinkTarget(_)
        | TaskError::DuplicateTwice
        | TaskError::OwnParent
        | TaskError::UnknownParent
        | TaskError::ParentIsDescendant
        | TaskError::WaitOnDescendant) => UiError::Invalid(capitalise(&e.to_string())),
        e @ (TaskError::AlreadyAChild
        | TaskError::ParentClosed(_)
        | TaskError::ParentInBacklog
        | TaskError::BacklogAction(_)
        | TaskError::MoveMakesAncestorWait { .. }) => UiError::Conflict(capitalise(&e.to_string())),
        e @ (TaskError::ReasonRequired
        | TaskError::NothingToUpdate
        | TaskError::WaitOnSelf
        | TaskError::WaitTargetNotFound
        | TaskError::WaitOnClosed(_)
        | TaskError::WaitAlreadySatisfied(..)
        | TaskError::UntilWithoutDependency
        | TaskError::WaitOnAncestor
        | TaskError::WaitCycle(_)
        | TaskError::EmptyPlan
        | TaskError::InvalidSpecs(_)
        | TaskError::InvalidOrder(_)
        | TaskError::NoteRequired
        | TaskError::UnknownProject
        | TaskError::InvalidLeaseTtl
        | TaskError::ChildExtraProjects
        | TaskError::ChildProjectMismatch
        | TaskError::InvalidField { .. }
        | TaskError::Paths(_)
        | TaskError::UrgentHumanOnly
        | TaskError::SourceCapped
        | TaskError::TaskNestingLimit(_)
        | TaskError::OptionRequired
        | TaskError::Guard(_)) => UiError::Invalid(capitalise(&e.to_string())),
    }
}

/// Service messages are lower-case fragments; pages show sentences.
fn capitalise(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => format!("{}{}.", c.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn task_id(raw: &str) -> UiResult<TaskId> {
    raw.parse().map_err(|_| UiError::NotFound("No such task."))
}

/// An optional id field: blank is `None`, garbage is a 422.
fn opt_id<T: std::str::FromStr>(raw: &str, what: &str) -> UiResult<Option<T>> {
    match raw.trim() {
        "" => Ok(None),
        s => s
            .parse()
            .map(Some)
            .map_err(|_| UiError::Invalid(format!("Bad {what}."))),
    }
}

fn importance(raw: &str) -> UiResult<Importance> {
    match raw.trim() {
        "" => Ok(Importance::Normal),
        s => s
            .parse()
            .map_err(|_| UiError::Invalid("Importance is normal, high or urgent.".into())),
    }
}

fn required_body(body: &str) -> UiResult<()> {
    if body.trim().is_empty() {
        return Err(UiError::Invalid("A message needs some text.".into()));
    }
    Ok(())
}

fn subject(raw: &str) -> Option<String> {
    Some(raw.trim().to_string()).filter(|s| !s.is_empty())
}

// ---------------------------------------------------------------- tasks

/// The new-task form: `project` (the lead), repeated `also` (other participating projects,
/// top-level tasks only), `plan_first` and `start_now` (a ticked checkbox sends `on`; an
/// unticked one sends nothing), `title`, `body`, `parent` and `priority` (blank is normal). Parsed by hand because a checkbox list repeats its field name.
#[derive(Default)]
struct CreateTaskForm {
    project: String,
    also: Vec<String>,
    plan_first: bool,
    start_now: bool,
    /// **Add to backlog**: parked until the human presses Start (Start now is ignored).
    backlog: bool,
    title: String,
    body: String,
    parent: String,
    priority: String,
    size: String,
    estimate_rationale: String,
    requirements: Vec<String>,
}

impl CreateTaskForm {
    fn parse(raw: &[u8]) -> UiResult<Self> {
        let fields: Vec<(String, String)> =
            serde_urlencoded::from_bytes(raw).map_err(|_| UiError::Invalid("Bad form.".into()))?;
        let mut form = CreateTaskForm::default();
        for (k, v) in fields {
            match k.as_str() {
                "project" => form.project = v,
                "also" => form.also.push(v),
                "plan_first" => form.plan_first = v == "on",
                "start_now" => form.start_now = v == "on",
                "backlog" => form.backlog = v == "on",
                "title" => form.title = v,
                "body" => form.body = v,
                "parent" => form.parent = v,
                "priority" => form.priority = v,
                "size" => form.size = v,
                "estimate_rationale" => form.estimate_rationale = v,
                "requirements" => form.requirements.extend(
                    v.split([',', '\n'])
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                ),
                _ => {}
            }
        }
        Ok(form)
    }
}

pub async fn create_task(
    State(state): State<AppState>,
    RawForm(raw): RawForm,
) -> UiResult<Response> {
    let form = CreateTaskForm::parse(&raw)?;
    let mut also = Vec::new();
    for raw in &form.also {
        also.extend(opt_id::<ProjectId>(raw, "project")?);
    }
    let task = state
        .tasks
        .create_as_human(crate::service::tasks::HumanTask {
            project: opt_id(&form.project, "project")?,
            also,
            title: form.title,
            body: form.body,
            parent: opt_id::<TaskId>(&form.parent, "parent task")?,
            plan_first: form.plan_first,
            start_now: form.start_now,
            backlog: form.backlog,
            priority: parse_priority(&form.priority)?,
            size: Some(form.size),
            estimate_rationale: Some(form.estimate_rationale),
            requirements: form.requirements,
        })
        .await
        .map_err(task_error)?;
    Ok(see_other(&format!("/ui/tasks/{}", task.id)))
}

#[derive(Deserialize)]
pub struct DecisionForm {
    #[serde(default)]
    note: String,
    /// The plan message the human read; the decision applies only while it is the latest.
    #[serde(default)]
    plan: String,
    /// A quick reply to the plan's lettered options: approves with it as the note.
    #[serde(default)]
    option: String,
    /// Set by the quick-reply form: it approves only with one of the options chosen.
    #[serde(default)]
    choose: String,
    /// The page to return to: the board, the overview or the Needs you page (anything else:
    /// the task page).
    #[serde(default)]
    back: String,
}

/// Where an action taken on a Needs-you card returns, by the page that showed it (`back`):
/// the board's strip, Home's Needs you section, or the full Needs you page; `None` for any
/// other page. Each keeps the project scope its URL chose
/// (`?project=<key>`, or blank for an explicit All projects), so the remembered scope does
/// not replace it; any other query, or any other page, is refused.
pub(super) fn needs_return(back: &str) -> Option<String> {
    let (path, query) = match back.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (back, None),
    };
    let scope = match query {
        None => String::new(),
        Some(q) => format!("?{}", scope_query(q)?),
    };
    match path {
        "/ui/board" => Some(format!("/ui/board{scope}#needs-you")),
        "/ui/" => Some(format!("/ui/{scope}#needs-you")),
        super::needs::NEEDS_PAGE => Some(format!("{}{scope}", super::needs::NEEDS_PAGE)),
        _ => None,
    }
}

/// A return page's query when it is exactly one `project` (a key or id, or blank), encoded
/// afresh so nothing else in it survives.
fn scope_query(query: &str) -> Option<String> {
    let pairs: Vec<(String, String)> = serde_urlencoded::from_str(query).ok()?;
    let [(key, value)] = pairs.as_slice() else {
        return None;
    };
    let value = value.trim();
    let label = crate::service::identity::check_label(
        "project",
        value,
        crate::service::identity::PROJECT_KEY_MAX,
        true,
    );
    if key != "project" || label.is_err() {
        return None;
    }
    serde_urlencoded::to_string([("project", value)]).ok()
}

/// Where a decision returns to: one of the pages that show "Needs you", else the task.
fn back_to(back: &str, id: TaskId) -> String {
    needs_return(back).unwrap_or_else(|| format!("/ui/tasks/{id}"))
}

fn plan_id(raw: &str) -> UiResult<MessageId> {
    opt_id(raw, "plan")?.ok_or_else(|| UiError::Invalid("Which plan? Reload the page.".into()))
}

/// A decision on a plan that has since been replaced sends the human back to the task page,
/// which says so and shows the new plan.
fn decided(
    result: Result<crate::domain::Task, TaskError>,
    back: &str,
    id: TaskId,
) -> UiResult<Response> {
    match result {
        Ok(_) => Ok(see_other(&back_to(back, id))),
        Err(TaskError::PlanChanged) => {
            Ok(see_other(&format!("/ui/tasks/{id}?plan_changed=1#plan")))
        }
        Err(e) => Err(task_error(e)),
    }
}

/// The human approves the submitted plan they read; the task becomes `claimed`.
pub async fn approve_plan(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<DecisionForm>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    let plan = plan_id(&form.plan)?;
    decided(
        state
            .tasks
            .approve_plan_choosing(id, plan, &form.option, &form.note, !form.choose.is_empty())
            .await,
        &form.back,
        id,
    )
}

/// The human's decision on a pending spec change: the proposal they read and an optional note.
#[derive(Deserialize)]
pub struct SpecChangeForm {
    #[serde(default)]
    proposal: String,
    #[serde(default)]
    note: String,
    #[serde(default)]
    back: String,
}

/// Approve (`approve`) or reject the spec change the form names. One that was replaced or
/// decided meanwhile returns to the task page, which shows the current one.
async fn decide_spec_change(
    state: AppState,
    id: String,
    form: SpecChangeForm,
    approve: bool,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    let proposal = opt_id(&form.proposal, "spec change")?
        .ok_or_else(|| UiError::Invalid("Which spec change? Reload the page.".into()))?;
    match state
        .tasks
        .decide_spec_change(id, proposal, approve, Some(&form.note))
        .await
    {
        Ok(_) => Ok(see_other(&back_to(&form.back, id))),
        Err(TaskError::SpecChangeStale) => Ok(see_other(&format!("/ui/tasks/{id}#spec-change"))),
        Err(e) => Err(task_error(e)),
    }
}

pub async fn approve_spec_change(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<SpecChangeForm>,
) -> UiResult<Response> {
    decide_spec_change(state, id, form, true).await
}

pub async fn reject_spec_change(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<SpecChangeForm>,
) -> UiResult<Response> {
    decide_spec_change(state, id, form, false).await
}

/// The human's Stop on a plan's pending automatic approval: it applies only to the plan
/// the form names. A Stop that came too late (approved already) or found nothing pending
/// returns to the task page, which says what happened.
pub async fn stop_plan_auto(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<DecisionForm>,
) -> UiResult<Response> {
    use crate::service::tasks::PlanAutoStop;
    let id = task_id(&id)?;
    let plan = plan_id(&form.plan)?;
    match state
        .tasks
        .stop_plan_auto(id, plan)
        .await
        .map_err(task_error)?
    {
        PlanAutoStop::Stopped => Ok(see_other(&back_to(&form.back, id))),
        PlanAutoStop::AlreadyApproved => {
            Ok(see_other(&format!("/ui/tasks/{id}?auto=approved#plan")))
        }
        PlanAutoStop::NothingPending => Ok(see_other(&format!("/ui/tasks/{id}?auto=none#plan"))),
    }
}

#[derive(Deserialize)]
pub struct SourceDecisionForm {
    pub back: String,
}

pub async fn approve_source_install(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<SourceDecisionForm>,
) -> UiResult<Response> {
    decide_source_install(state, id, form.back, "approved").await
}

pub async fn reject_source_install(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<SourceDecisionForm>,
) -> UiResult<Response> {
    decide_source_install(state, id, form.back, "rejected").await
}

async fn decide_source_install(
    state: AppState,
    id: String,
    back: String,
    decision: &'static str,
) -> UiResult<Response> {
    let id = uuid::Uuid::parse_str(&id)
        .map_err(|_| UiError::Invalid("invalid source approval id".into()))?;
    // An "installed commit not approved" card is only closed (Mark resolved).
    if let Some(change) = state
        .store
        .open_pending_changes()
        .await?
        .into_iter()
        .find(|x| x.id == id && x.kind == crate::service::plugin_asks::COMMIT_KIND)
    {
        state
            .store
            .decide_pending_change(change.id, decision, "owner", state.clock.now())
            .await?;
        let target = if back.starts_with("/ui/") {
            back
        } else {
            "/ui/#needs-you".into()
        };
        return Ok(see_other(&target));
    }
    let done = match crate::service::sources::decide_install(
        &*state.store,
        id,
        decision == "approved",
        "owner",
        state.clock.now(),
    )
    .await
    {
        Ok(done) => done,
        Err(crate::store::StoreError::NotFound(_)) => {
            return Err(UiError::Invalid("source approval is no longer open".into()));
        }
        Err(error) => return Err(error.into()),
    };
    if !done {
        return Err(UiError::Invalid(
            "the source moved since this card was written; reload Needs you".into(),
        ));
    }
    let target = if back.starts_with("/ui/") {
        back
    } else {
        "/ui/#needs-you".into()
    };
    Ok(see_other(&target))
}

/// Approves a source update card: pins a reviewed update, keeps an automatic one, or follows a
/// moved repository again.
pub async fn approve_source_update(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<SourceDecisionForm>,
) -> UiResult<Response> {
    decide_source_update(state, id, form.back, true).await
}

/// Rejects a source update card: the served commit stays, an automatic update is reverted.
pub async fn reject_source_update(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<SourceDecisionForm>,
) -> UiResult<Response> {
    decide_source_update(state, id, form.back, false).await
}

async fn decide_source_update(
    state: AppState,
    id: String,
    back: String,
    approve: bool,
) -> UiResult<Response> {
    let id = uuid::Uuid::parse_str(&id)
        .map_err(|_| UiError::Invalid("invalid source update id".into()))?;
    let done = match crate::service::sources::updates::decide(
        &*state.store,
        id,
        approve,
        "owner",
        state.clock.now(),
    )
    .await
    {
        Ok(done) => done,
        Err(crate::store::StoreError::NotFound(_)) => {
            return Err(UiError::Invalid("source update is no longer open".into()));
        }
        Err(crate::store::StoreError::Invalid(why)) => return Err(UiError::Invalid(why)),
        Err(error) => return Err(error.into()),
    };
    if !done {
        return Err(UiError::Invalid(
            "the source changed since this card was written; reload Needs you".into(),
        ));
    }
    let target = if back.starts_with("/ui/") {
        back
    } else {
        "/ui/#needs-you".into()
    };
    Ok(see_other(&target))
}

/// The human asks for changes to the submitted plan (a note is required).
pub async fn request_plan_changes(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<DecisionForm>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    let plan = plan_id(&form.plan)?;
    decided(
        state.tasks.request_plan_changes(id, plan, &form.note).await,
        &form.back,
        id,
    )
}

#[derive(Deserialize)]
pub struct RequestForm {
    /// The task version the human read; the decision applies only while it is current.
    /// Required: a form without it is refused rather than decided at version 0.
    #[serde(default)]
    version: Option<i64>,
    #[serde(default)]
    note: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    back: String,
}

/// A decision on a request that has since changed says so (409) instead of acting on it.
fn request_error(e: TaskError) -> UiError {
    match e {
        TaskError::RequestChanged => {
            UiError::Conflict("Nothing was done: this request changed — review it again.".into())
        }
        e => task_error(e),
    }
}

impl RequestForm {
    /// The version the human read; a form without one is a 400, so the stale guard cannot
    /// be skipped.
    fn version(&self) -> UiResult<i64> {
        self.version.ok_or(UiError::BadRequest(
            "Nothing was done: the form has no version.",
        ))
    }
}

/// The human approves work request `id` as they read it; it is routed or queued.
pub async fn approve_request(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<RequestForm>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    state
        .tasks
        .approve_request(id, form.version()?)
        .await
        .map_err(request_error)?;
    Ok(see_other(&back_to(&form.back, id)))
}

/// The human declines work request `id`, with an optional note to the requester.
pub async fn decline_request(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<RequestForm>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    state
        .tasks
        .decline_request(id, form.version()?, Some(&form.note))
        .await
        .map_err(request_error)?;
    Ok(see_other(&back_to(&form.back, id)))
}

/// The human answers the requester in the request's thread. The request stays pending; the
/// requester's agent is woken to read the answer. (A requested task has no owner, so the
/// thread post itself wakes nobody.)
pub async fn reply_request(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<RequestForm>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    let version = form.version()?;
    required_body(&form.body)?;
    state
        .messages
        .reply_to_request(id, version, form.body)
        .await
        .map_err(|e| match e {
            MessageError::NotFound("task") => UiError::NotFound("No such task."),
            e => message_error(e),
        })?;
    Ok(see_other(&back_to(&form.back, id)))
}

#[derive(Deserialize)]
pub struct PriorityForm {
    #[serde(default)]
    priority: String,
}

/// `POST /ui/tasks/{id}/priority`: the human sets the task's priority (any value, urgent
/// included) while it is not done or cancelled.
pub async fn set_priority(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<PriorityForm>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    let priority = parse_priority(&form.priority)?
        .ok_or_else(|| UiError::Invalid("Priority is low, normal, high or urgent.".into()))?;
    state
        .tasks
        .set_priority(Caller::Human, id, priority)
        .await
        .map_err(task_error)?;
    Ok(see_other(&format!("/ui/tasks/{id}")))
}

#[derive(Deserialize)]
pub struct EstimateForm {
    size: String,
    rationale: String,
    #[serde(default)]
    requirements: String,
}

pub async fn revise_estimate(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<EstimateForm>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    let requirements: Vec<String> = form
        .requirements
        .split([',', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    revise_estimate_as_human(&state, id, &form.size, &form.rationale, &requirements).await?;
    Ok(see_other(&format!("/ui/tasks/{id}")))
}

/// Revises the task's size (when it changes; `rationale` is required then) and sets its
/// capability requirements, as the human. Shared with the operator API.
pub(crate) async fn revise_estimate_as_human(
    state: &AppState,
    id: TaskId,
    size: &str,
    rationale: &str,
    requirements: &[String],
) -> UiResult<()> {
    let size =
        crate::service::sizing::parse_size(size).map_err(|e| UiError::Invalid(e.to_string()))?;
    crate::service::sizing::parse_requirements(requirements)
        .map_err(|e| UiError::Invalid(e.to_string()))?;
    let sizing =
        crate::service::sizing::SizingService::new(state.store.clone(), state.clock.clone())
            .with_events(
                state.bus.clone(),
                crate::delivery::engine::github::github_host(&state.config.github.api_url),
            );
    let current = state
        .store
        .get_task(id)
        .await?
        .ok_or(UiError::NotFound("No such task."))?;
    if current.size != size {
        sizing
            .revise_estimate(Caller::Human, id, size, rationale)
            .await
            .map_err(|e| UiError::Invalid(e.to_string()))?;
    }
    sizing
        .set_requirements(Caller::Human, id, requirements)
        .await
        .map_err(|e| UiError::Invalid(e.to_string()))?;
    Ok(())
}

/// A form's priority field: blank is `None`; anything but the four words is refused.
fn parse_priority(raw: &str) -> UiResult<Option<Priority>> {
    match raw.trim() {
        "" => Ok(None),
        v => v
            .parse()
            .map(Some)
            .map_err(|_| UiError::Invalid("Priority is low, normal, high or urgent.".into())),
    }
}

#[derive(Deserialize)]
pub struct AddProjectForm {
    #[serde(default)]
    project: String,
}

/// Adds a participating project to a top-level task.
pub async fn add_project(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<AddProjectForm>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    let project: ProjectId = opt_id(&form.project, "project")?
        .ok_or_else(|| UiError::Invalid("Pick a project.".into()))?;
    state
        .tasks
        .add_projects(Caller::Human, id, &[project])
        .await
        .map_err(task_error)?;
    Ok(see_other(&format!("/ui/tasks/{id}")))
}

#[derive(Deserialize)]
pub struct RelatedForm {
    /// The other task: its id, or a link to its page.
    #[serde(default)]
    task: String,
    /// `relates`, `follow-up`, `duplicate`, `blocked-by` or `blocks`.
    #[serde(default)]
    kind: String,
    /// With `blocked-by` / `blocks`: the stage the blocker must reach (`merged`, `released`,
    /// `deployed`, `done`); empty for the default.
    #[serde(default)]
    until: String,
}

/// Links the task to another one as the human. A refusal (an unknown task, a cycle, too
/// many links, a kind it does not know) renders the task page again with the reason in the
/// Link a task form and the values typed kept: `422`, or `409` for a conflict.
pub async fn add_related(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Path(id): Path<String>,
    Form(form): Form<RelatedForm>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    let result = add_related_as_human(&state, id, &form.task, &form.kind, &form.until).await;
    let (status, why) = match result {
        Ok(_) => return Ok(see_other(&format!("/ui/tasks/{id}"))),
        Err(UiError::Invalid(why)) => (StatusCode::UNPROCESSABLE_ENTITY, why),
        Err(UiError::Conflict(why)) => (StatusCode::CONFLICT, why),
        Err(e) => return Err(e),
    };
    let link_form = LinkForm {
        error: Some(why),
        task: form.task.trim().to_string(),
        kind: form.kind.trim().to_string(),
        until: form.until.trim().to_string(),
    };
    let page =
        render_task_page_with(&state, session, id, TaskQuery::default(), None, link_form).await?;
    Ok((status, page).into_response())
}

/// Links task `id` to `task` (an id or a link to its page) as the human: `kind` is
/// `relates`, `follow-up`, `duplicate`, `blocked-by` or `blocks`, `until` the stage a
/// blocker must reach (empty: the default). Shared with the operator API.
pub(crate) async fn add_related_as_human(
    state: &AppState,
    id: TaskId,
    task: &str,
    kind: &str,
    until: &str,
) -> UiResult<()> {
    let target = pasted_task(task)?;
    let kind: LinkKind = kind.trim().parse().map_err(|_| {
        UiError::Invalid("A link is relates, follow-up, duplicate, blocked-by or blocks.".into())
    })?;
    let until: Vec<(TaskId, crate::domain::DependUntil)> = match until.trim() {
        "" => Vec::new(),
        raw => {
            let until = raw.parse().map_err(|_| {
                UiError::Invalid("Wait for merged, released, deployed or done.".into())
            })?;
            if kind.stored().0 != LinkKind::BlockedBy {
                return Err(UiError::Invalid(
                    "A stage to wait for goes only with blocked by or blocking.".into(),
                ));
            }
            vec![(target, until)]
        }
    };
    state
        .tasks
        .relate_with(Caller::Human, id, &[(target, kind)], &[], &until)
        .await
        .map_err(task_error)?;
    Ok(())
}

/// A task id typed or pasted by the human: a bare id or a link to its page.
pub(crate) fn pasted_task(raw: &str) -> UiResult<TaskId> {
    let raw = raw.trim().trim_end_matches('/');
    let raw = raw.split(['?', '#']).next().unwrap_or_default();
    let raw = raw.rsplit('/').next().unwrap_or_default();
    opt_id(raw, "task id")?
        .ok_or_else(|| UiError::Invalid("Give the other task's id or link.".into()))
}

#[derive(Deserialize)]
pub struct ParentForm {
    /// The new parent: its id, or a link to its page.
    #[serde(default)]
    parent: String,
}

/// Moves a top-level task under a parent as the human.
pub async fn move_under(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<ParentForm>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    let parent = pasted_task(&form.parent)?;
    state
        .tasks
        .move_under(Caller::Human, id, parent)
        .await
        .map_err(task_error)?;
    Ok(see_other(&format!("/ui/tasks/{id}")))
}

/// Removes the link between the task and `other`, whichever task added it.
pub async fn remove_related(
    State(state): State<AppState>,
    Path((id, other)): Path<(String, String)>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    let other = task_id(&other)?;
    state
        .tasks
        .relate(Caller::Human, id, &[], &[other])
        .await
        .map_err(task_error)?;
    Ok(see_other(&format!("/ui/tasks/{id}")))
}

#[derive(Deserialize)]
pub struct PostForm {
    #[serde(default)]
    body: String,
    #[serde(default)]
    subject: String,
    #[serde(default)]
    importance: String,
    /// The page to return to: the board, the overview or the Needs you page (a "Blocked on
    /// you" reply), else the
    /// task page.
    #[serde(default)]
    back: String,
}

/// Posts into the task's thread as the human.
pub async fn post_to_thread(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<PostForm>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    required_body(&form.body)?;
    if state.store.get_task(id).await?.is_none() {
        return Err(UiError::NotFound("No such task."));
    }
    state
        .messages
        .send(
            &Actor::Human,
            NewMessage {
                to: Address::Task(id),
                subject: subject(&form.subject),
                body: form.body,
                importance: importance(&form.importance)?,
                reply_to: None,
            },
        )
        .await
        .map_err(message_error)?;
    Ok(see_other(&back_to(&form.back, id)))
}

#[derive(Deserialize)]
pub struct HumanQuestionAnswerForm {
    #[serde(default)]
    revision: Option<i64>,
    #[serde(default)]
    answer: String,
    #[serde(default)]
    note: String,
    #[serde(default)]
    back: String,
}

/// Answers the current structured human question and resumes its waiting owner.
pub async fn answer_human_question(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<HumanQuestionAnswerForm>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    let revision = form
        .revision
        .ok_or_else(|| UiError::Invalid("Reload the question before answering it.".into()))?;
    required_body(&form.answer)?;
    state
        .tasks
        .answer_human_question(id, revision, &form.answer, Some(&form.note))
        .await
        .map_err(task_error)?;
    Ok(see_other(&back_to(&form.back, id)))
}

/// The page a task action returns to: `back` when it names Needs you, else the task.
#[derive(Deserialize, Default)]
pub struct TaskBackForm {
    #[serde(default)]
    back: String,
}

pub async fn force_release(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<TaskBackForm>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    state.tasks.force_release(id).await.map_err(task_error)?;
    Ok(see_other(&back_to(&form.back, id)))
}

/// The task page's **Wake** (no `target`) and **Choose…** (`holder` or an agent id).
#[derive(Deserialize, Default)]
pub struct ForceWakeForm {
    #[serde(default)]
    target: String,
    #[serde(default)]
    back: String,
}

pub async fn force_wake(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<ForceWakeForm>,
) -> UiResult<Response> {
    use crate::service::wake::force::{ForceTarget, ForceWakeError};
    let id = task_id(&id)?;
    let target = match form.target.as_str() {
        "" => ForceTarget::Default,
        "holder" => ForceTarget::Holder,
        agent => ForceTarget::Agent(
            agent
                .parse()
                .map_err(|_| UiError::Invalid("choose the holder or an agent".into()))?,
        ),
    };
    let task = state
        .store
        .get_task(id)
        .await?
        .ok_or(UiError::NotFound("task"))?;
    match state.wake.force_wake(&task, target, None).await {
        Ok(_) => Ok(see_other(&back_to(&form.back, id))),
        Err(ForceWakeError::Store(e)) => Err(UiError::Internal(e.to_string())),
        Err(ForceWakeError::NoTarget(why)) => {
            Err(UiError::Conflict(format!("Nobody to wake: {why}")))
        }
        Err(e) => Err(UiError::Conflict(
            match e {
                ForceWakeError::NotWakeable => "This task is done, cancelled or in the backlog.",
                ForceWakeError::Paused => "Wake-ups are paused.",
                ForceWakeError::Unreachable => "That agent cannot be woken now (offline).",
                ForceWakeError::Ineligible => "That agent is not eligible for this task.",
                _ => "It was woken about this task less than a minute ago.",
            }
            .into(),
        )),
    }
}

pub async fn cancel(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<TaskBackForm>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    state
        .tasks
        .cancel(Caller::Human, id)
        .await
        .map_err(task_error)?;
    Ok(see_other(&back_to(&form.back, id)))
}

/// Posts `note` (when not blank) into task `id`'s thread as the human: what "Complete
/// anyway" records before a delivering task is marked done.
pub(crate) async fn post_human_note(state: &AppState, id: TaskId, note: &str) -> UiResult<()> {
    if note.trim().is_empty() {
        return Ok(());
    }
    state
        .messages
        .send(
            &Actor::Human,
            NewMessage {
                to: Address::Task(id),
                subject: Some("Completed without a merged PR".into()),
                body: note.to_string(),
                importance: Importance::Normal,
                reply_to: None,
            },
        )
        .await
        .map_err(message_error)?;
    Ok(())
}

// ---------------------------------------------------------------- delivery

/// The outcome of a delivery action: back to the task page, or the page again with the
/// refusal (the service's own message) in the Delivery panel.
async fn delivery_outcome(
    state: &AppState,
    session: SessionCtx,
    id: TaskId,
    result: Result<Task, DeliveryError>,
) -> UiResult<Response> {
    let e = match result {
        Ok(_) => return Ok(see_other(&format!("/ui/tasks/{id}"))),
        Err(DeliveryError::Task(e @ (TaskError::NotFound | TaskError::Store(_)))) => {
            return Err(task_error(e));
        }
        Err(DeliveryError::Store(e)) => return Err(e.into()),
        Err(e) => e,
    };
    let status = match e {
        DeliveryError::BadPrUrl(_) => StatusCode::UNPROCESSABLE_ENTITY,
        _ => StatusCode::CONFLICT,
    };
    let page = render_task_page(
        state,
        session,
        id,
        TaskQuery::default(),
        Some(e.to_string()),
    )
    .await?;
    Ok((status, page).into_response())
}

#[derive(Deserialize)]
pub struct PrForm {
    url: String,
}

pub async fn link_pr(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Path(id): Path<String>,
    Form(form): Form<PrForm>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    let result = state.delivery.link_pr(Caller::Human, id, &form.url).await;
    delivery_outcome(&state, session, id, result).await
}

pub async fn unlink_pr(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Path(id): Path<String>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    let result = state
        .delivery
        .unlink_pr(id, None, crate::domain::Actor::Human, None)
        .await;
    delivery_outcome(&state, session, id, result).await
}

pub async fn advance_stage(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Path(id): Path<String>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    let result = state.delivery.advance(id).await;
    delivery_outcome(&state, session, id, result).await
}

/// **Recheck now**: asks the delivery engine to observe the task's repo at once.
pub async fn recheck(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Path(id): Path<String>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    let Err(refusal) = recheck_task(&state, id).await? else {
        return Ok(see_other(&format!("/ui/tasks/{id}?rechecked=1")));
    };
    let page = render_task_page(
        &state,
        session,
        id,
        TaskQuery::default(),
        Some(refusal.to_string()),
    )
    .await?;
    Ok((StatusCode::CONFLICT, page).into_response())
}

/// Asks the delivery engine to observe task `id`'s repo at once; `Err` with the refusal in
/// words when the GitHub source is off or the task has no GitHub PR. Shared with the
/// operator API.
pub(crate) async fn recheck_task(
    state: &AppState,
    id: TaskId,
) -> UiResult<Result<(), &'static str>> {
    let repo = state
        .store
        .task_pr(id)
        .await?
        .filter(|pr| pr.number.is_some())
        .and_then(|pr| crate::delivery::links::RepoRef::parse(&pr.repo));
    match (&state.engine_handle, repo) {
        (None, _) => Ok(Err(
            "The GitHub source is off: set AXL_GITHUB_TOKEN (or a GitHub App) and restart the server.",
        )),
        (Some(_), None) => Ok(Err("This task has no GitHub pull request to recheck.")),
        (Some(_), Some(repo)) => {
            let host = crate::delivery::engine::github::github_host(&state.config.github.api_url);
            state
                .bus
                .nudge_engine(&host, &repo, crate::store::WorkOrigin::Manual)
                .await?;
            Ok(Ok(()))
        }
    }
}

/// **Merge PR**: re-checks readiness and merges on GitHub, or adds the PR to its base
/// branch's merge queue (see
/// `DeliveryService::merge_from_ui`). A refusal renders the task page with the reason, `409`.
pub async fn merge_pr(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Path(id): Path<String>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    let refusal = match state
        .delivery
        .merge_from_ui(id, state.merger.as_deref())
        .await
    {
        Ok(outcome) => {
            if let (Some(_), Some(repo)) = (
                &state.engine_handle,
                state
                    .store
                    .task_pr(id)
                    .await?
                    .and_then(|pr| crate::delivery::links::RepoRef::parse(&pr.repo)),
            ) {
                let host =
                    crate::delivery::engine::github::github_host(&state.config.github.api_url);
                state
                    .bus
                    .nudge_engine(&host, &repo, crate::store::WorkOrigin::Manual)
                    .await?;
            }
            let notice = match outcome {
                crate::service::delivery::merge::MergeOutcome::Merged(_) => "?merged=1",
                crate::service::delivery::merge::MergeOutcome::Queued(_) => "?queued=1",
                crate::service::delivery::merge::MergeOutcome::Pending { .. } => {
                    "?merge_requested=1"
                }
                crate::service::delivery::merge::MergeOutcome::Failed { .. } => "?merge_failed=1",
            };
            return Ok(see_other(&format!("/ui/tasks/{id}{notice}")));
        }
        Err(crate::service::delivery::merge::MergeError::Delivery(
            e @ crate::service::delivery::DeliveryError::Store(_),
        )) => {
            return Err(UiError::Internal(e.to_string()));
        }
        Err(e) => e.to_string(),
    };
    let page = render_task_page(&state, session, id, TaskQuery::default(), Some(refusal)).await?;
    Ok((StatusCode::CONFLICT, page).into_response())
}

#[derive(Deserialize)]
pub struct MarkDoneForm {
    /// Recorded with the `done` event; for a `delivering` task, posted into its thread
    /// first (`post_human_note`, "Complete anyway").
    #[serde(default)]
    note: String,
    /// `only` or `subtree`; empty asks first when the task has open subtasks.
    #[serde(default)]
    scope: String,
    /// Where to return when the delivering task is marked done (Needs you, else the task).
    #[serde(default)]
    back: String,
}

/// `POST /ui/tasks/{id}/mark-done`: an `open`, `claimed`, `blocked` or `review` task is
/// recorded done by the human (`TaskService::mark_done_by_human`); any other goes to
/// `DeliveryService::mark_done` (a `delivering` task skips its remaining stages). Without a `scope`, a task with open subtasks gets the
/// confirm page that asks whether they are marked done too.
pub async fn mark_done(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Path(id): Path<String>,
    Form(form): Form<MarkDoneForm>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    let task = state
        .store
        .get_task(id)
        .await?
        .ok_or(UiError::NotFound("No such task."))?;
    // Delivering skips its stages; a state the human path does not take (done, cancelled,
    // planning, requested) gets that path's refusal in the Delivery panel, as before.
    if !crate::service::tasks::HUMAN_DONE_FROM.contains(&task.status) {
        if task.status == crate::domain::TaskStatus::Delivering {
            post_human_note(&state, id, &form.note).await?;
        }
        let result = state.delivery.mark_done(id).await;
        if result.is_ok() && needs_return(&form.back).is_some() {
            return Ok(back_to_needs(&form.back));
        }
        return delivery_outcome(&state, session, id, result).await;
    }
    let scope = match form.scope.as_str() {
        "only" => DoneScope::Only,
        "subtree" => DoneScope::WithOpenSubtree,
        "" => {
            let open = state.tasks.open_descendants(id).await.map_err(task_error)?;
            if !open.is_empty() {
                return super::task_page::render_mark_done_confirm(
                    &state, session, &task, open, form.note,
                )
                .await;
            }
            DoneScope::Only
        }
        _ => return Err(UiError::Invalid("Unknown scope.".into())),
    };
    let note = Some(form.note).filter(|n| !n.trim().is_empty());
    state
        .tasks
        .mark_done_by_human(id, note, scope)
        .await
        .map_err(task_error)?;
    Ok(see_other(&format!("/ui/tasks/{id}")))
}

// ---------------------------------------------------------------- ack

#[derive(Deserialize)]
pub struct AckForm {
    /// The page to return to (see `ack_back`).
    #[serde(default)]
    back: String,
}

/// Where an ack returns to: the board or Activity (with any query), else the board. `//`,
/// `/\`, absolute URLs, non-ASCII text and other UI pages all fall back, so the redirect never leaves the UI.
fn ack_back(back: &str) -> &str {
    let ok = |page: &str| {
        back == page
            || back
                .strip_prefix(page)
                .is_some_and(|rest| rest.starts_with('?'))
    };
    if (ok("/ui/board") || ok("/ui/activity"))
        && back.is_ascii()
        && !back.chars().any(char::is_control)
    {
        back
    } else {
        "/ui/board"
    }
}

/// `POST /ui/tasks/{id}/ack`: marks one finished task as seen. An unknown or not-done id is
/// a no-op.
///
/// With htmx (the board's Ack button) the card goes in place: the button's form is
/// removed and the card with it, out of band, and the Done column's "N unseen" follows.
pub async fn ack_task(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<AckForm>,
) -> UiResult<Response> {
    let item = super::transport::is_item_request(&headers);
    let done = async {
        let id = task_id(&id)?;
        state.tasks.ack_done(&[id]).await.map_err(task_error)?;
        Ok::<_, UiError>(id)
    }
    .await;
    // The card goes, out of band, with the Done column's new count.
    let body = match &done {
        Ok(id) if item => format!(
            r#"<div id="task-{id}" hx-swap-oob="delete"></div>{}"#,
            super::views::done_unseen_oob(&state, ack_back(&form.back)).await?
        ),
        _ => String::new(),
    };
    super::transport::answer_item_with_counters(
        &state,
        &session,
        &headers,
        &form.back,
        done.map(|_| see_other(ack_back(&form.back))),
        super::transport::Change::None,
        body,
    )
    .await
}

/// `POST /ui/done/ack` (`csrf`, `back`, repeated `id`): marks exactly the listed finished
/// tasks as seen (the board's Ack all and History's Ack these). One unparsable id refuses the
/// whole batch.
pub async fn ack_done(State(state): State<AppState>, RawForm(raw): RawForm) -> UiResult<Response> {
    let fields: Vec<(String, String)> =
        serde_urlencoded::from_bytes(&raw).map_err(|_| UiError::Invalid("Bad form.".into()))?;
    let mut ids = Vec::new();
    let mut back = "";
    for (k, v) in &fields {
        match k.as_str() {
            "id" => ids.push(
                v.parse::<TaskId>()
                    .map_err(|_| UiError::Invalid("Bad task id.".into()))?,
            ),
            "back" => back = v,
            _ => {}
        }
    }
    if !ids.is_empty() {
        state.tasks.ack_done(&ids).await.map_err(task_error)?;
    }
    Ok(see_other(ack_back(back)))
}

// ---------------------------------------------------------------- messages

#[derive(Deserialize)]
pub struct MessageForm {
    /// `project`, `agent` or `task`; may instead prefix `to` as `kind:id`.
    #[serde(default)]
    to_kind: String,
    #[serde(default)]
    to: String,
    #[serde(default)]
    subject: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    importance: String,
    #[serde(default)]
    reply_to: String,
    /// The quick reply clicked, if any: it leads the body, before any typed text.
    #[serde(default)]
    option: String,
    /// A Needs-you card's page (`/ui/`, `/ui/board` or `/ui/needs`) to return to.
    #[serde(default)]
    back: String,
    /// Activity's scope when it was sent from there: a project, or blank for All projects.
    #[serde(default)]
    project: Option<String>,
}

/// The reply body: a clicked quick reply, then (after a blank line) whatever was typed.
fn reply_body(option: &str, typed: String) -> String {
    match (option.trim(), typed.trim().is_empty()) {
        ("", _) => typed,
        (option, true) => option.to_string(),
        (option, false) => format!("{option}\n\n{typed}"),
    }
}

pub(crate) fn address(kind: &str, id: &str) -> UiResult<Address> {
    let bad = || UiError::Invalid("Pick who the message is for.".into());
    let id: uuid::Uuid = id.trim().parse().map_err(|_| bad())?;
    Ok(match kind.trim() {
        "project" => Address::Project(id.into()),
        "agent" => Address::Agent(id.into()),
        "task" => Address::Task(id.into()),
        _ => return Err(bad()),
    })
}

/// Sends a message as the human to a project, an agent or a task thread.
pub async fn send_message(
    State(state): State<AppState>,
    Form(form): Form<MessageForm>,
) -> UiResult<Response> {
    let body = reply_body(&form.option, form.body);
    required_body(&body)?;
    let to = match form.to_kind.trim() {
        "" => {
            let (kind, id) = form.to.split_once(':').unwrap_or(("", ""));
            address(kind, id)?
        }
        kind => address(kind, &form.to)?,
    };
    let reply_to = opt_id::<MessageId>(&form.reply_to, "message id")?;
    let project = form.project.as_deref();
    // A reply to the human's mail archives the human's copy of it in the same write.
    let sent = state
        .messages
        .send_as_human(NewMessage {
            to,
            subject: subject(&form.subject),
            body,
            importance: importance(&form.importance)?,
            reply_to,
        })
        .await
        .map_err(message_error)?;
    Ok(see_other(&match (needs_return(&form.back), reply_to) {
        (Some(page), Some(_)) => page,
        (None, Some(original)) => activity_return(&format!("m={original}"), project),
        (_, None) => activity_return(&format!("view=all&m={}", sent.id), project),
    }))
}

/// The page an item action's live counters are counted for: the page's own
/// (`counters_page`, its scope explicit), else the form's `back`.
fn counters_page<'a>(page: &'a str, back: &'a str) -> &'a str {
    if page.is_empty() { back } else { page }
}

#[derive(Deserialize)]
pub struct DismissForm {
    #[serde(default)]
    back: String,
    /// The page the live counters are counted for (`#counters-page`), else `back`.
    #[serde(default)]
    counters_page: String,
}

/// Marks a message handled without answering it: archived for the human only, then back
/// to the page that showed it.
///
/// With htmx (a reply card's Archive) the card goes in place and the page's counters come
/// back out of band, the unread count counted again after the archive.
pub async fn dismiss(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<DismissForm>,
) -> UiResult<Response> {
    let done = dismiss_one(&state, &id, &form).await;
    let key = format!("reply:{}", id.trim());
    let unread = match &done {
        Ok(_) if super::transport::is_item_request(&headers) => {
            state.messages.human_unread_count(None).await.ok()
        }
        _ => None,
    };
    super::transport::answer_item_with_counters(
        &state,
        &session,
        &headers,
        counters_page(&form.counters_page, &form.back),
        done,
        super::transport::Change::Remove {
            key: &key,
            need: super::needs::Need::Reply,
            unread,
        },
        String::new(),
    )
    .await
}

async fn dismiss_one(state: &AppState, id: &str, form: &DismissForm) -> UiResult<Response> {
    let id: MessageId = id
        .parse()
        .map_err(|_| UiError::NotFound("No such message."))?;
    if state.store.get_message(id).await?.is_none() {
        return Err(UiError::NotFound("No such message."));
    }
    state
        .messages
        .ack(Caller::Human, &[id])
        .await
        .map_err(message_error)?;
    Ok(see_other(&match form.back.as_str() {
        "/ui/inbox" | "/ui/activity" => "/ui/activity".to_string(),
        back => needs_return(back).unwrap_or_else(|| "/ui/board#needs-you".into()),
    }))
}

#[derive(Deserialize)]
pub struct ArchiveForm {
    /// Activity's scope when it was archived: a project, or blank for All projects.
    #[serde(default)]
    project: Option<String>,
}

/// Acks a message in the human inbox ("archive" hides it; nothing is deleted), then back
/// to Activity in the scope it was archived from.
pub async fn archive(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<ArchiveForm>,
) -> UiResult<Response> {
    let id: MessageId = id
        .parse()
        .map_err(|_| UiError::NotFound("No such message."))?;
    state
        .messages
        .ack(Caller::Human, &[id])
        .await
        .map_err(message_error)?;
    Ok(see_other(&activity_return("", form.project.as_deref())))
}

/// Activity with `query` (already encoded; may be blank) in `project`'s scope (a checked
/// project label, or blank for All projects), else without one.
fn activity_return(query: &str, project: Option<&str>) -> String {
    let scope = project
        .and_then(|p| serde_urlencoded::to_string([("project", p)]).ok())
        .and_then(|q| scope_query(&q));
    let all: Vec<&str> = [Some(query), scope.as_deref()]
        .into_iter()
        .flatten()
        .filter(|q| !q.is_empty())
        .collect();
    if all.is_empty() {
        "/ui/activity".to_string()
    } else {
        format!("/ui/activity?{}", all.join("&"))
    }
}

// ---------------------------------------------------------------- projects and tokens

#[derive(Deserialize)]
pub struct RenameForm {
    #[serde(default)]
    display_name: String,
    /// The project's page when renamed from there.
    #[serde(default)]
    back: String,
}

pub async fn rename_project(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<RenameForm>,
) -> UiResult<Response> {
    let id: ProjectId = id
        .parse()
        .map_err(|_| UiError::NotFound("No such project."))?;
    let name = clean_display_name(&form.display_name).map_err(|e| UiError::Invalid(e.into()))?;
    match state.store.rename_project(id, &name).await {
        Ok(()) => Ok(see_other(&super::projects::project_back(
            &form.back,
            "/ui/projects".into(),
        ))),
        Err(StoreError::NotFound(_)) => Err(UiError::NotFound("No such project.")),
        Err(e) => Err(e.into()),
    }
}

#[derive(Deserialize)]
pub struct AutonomyOffForm {
    #[serde(default)]
    back: String,
}

/// `POST /ui/projects/{id}/autonomy/off`: the kill switch. Sets the project's
/// `work.autonomy` to `off` and clears the wake reservations autonomous wakes left; back to
/// the project's row, or to Needs you when the No progress card sent it.
pub async fn autonomy_off(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<AutonomyOffForm>,
) -> UiResult<Response> {
    let id: ProjectId = id
        .parse()
        .map_err(|_| UiError::NotFound("No such project."))?;
    if state.store.get_project(id).await?.is_none() {
        return Err(UiError::NotFound("No such project."));
    }
    state
        .autonomy
        .turn_off(id)
        .await
        .map_err(|e| UiError::Internal(e.to_string()))?;
    Ok(match form.back.as_str() {
        back if needs_return(back).is_some() => back_to_needs(back),
        _ => see_other(&format!("/ui/projects/{id}#autonomy")),
    })
}

/// `POST /ui/projects/{id}/autonomy/wake-now`: the Needs you entry "N tasks waiting on
/// agents". Offers the project's waiting open tasks to free agents now as the human's Start
/// now, past autonomy's usage and build caps; back to Needs you, or to the project's row.
pub async fn autonomy_wake_now(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<AutonomyOffForm>,
) -> UiResult<Response> {
    let id: ProjectId = id
        .parse()
        .map_err(|_| UiError::NotFound("No such project."))?;
    if state.store.get_project(id).await?.is_none() {
        return Err(UiError::NotFound("No such project."));
    }
    state.autonomy.wake_now(id).await?;
    Ok(match form.back.as_str() {
        back if needs_return(back).is_some() => back_to_needs(back),
        _ => see_other(&format!("/ui/projects/{id}#autonomy")),
    })
}

/// `POST /ui/projects/{id}/delivery` (`csrf`, repeated `stage`): replaces the project's
/// delivery stages with exactly the ticked ones. An unknown stage refuses the whole save;
/// none ticked turns stages off.
pub async fn set_project_delivery(
    State(state): State<AppState>,
    Path(id): Path<String>,
    RawForm(raw): RawForm,
) -> UiResult<Response> {
    let id: ProjectId = id
        .parse()
        .map_err(|_| UiError::NotFound("No such project."))?;
    let fields: Vec<(String, String)> =
        serde_urlencoded::from_bytes(&raw).map_err(|_| UiError::Invalid("Bad form.".into()))?;
    let mut stages = Vec::new();
    let field = |name: &str| {
        fields
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };
    for (k, v) in &fields {
        if k == "stage" {
            match v.parse::<DeliveryStage>() {
                Ok(stage) => stages.push(stage),
                Err(_) => {
                    return Ok((StatusCode::BAD_REQUEST, "Unknown delivery stage.").into_response());
                }
            }
        }
    }
    let project = state
        .store
        .get_project(id)
        .await?
        .ok_or(UiError::NotFound("No such project."))?;
    // The sources and the required environment, when the form sends them; an older form
    // with stages only keeps them. Everything is checked before anything is written.
    let current = state
        .delivery
        .settings(&project)
        .await
        .map_err(|e| UiError::Internal(e.to_string()))?;
    let github = crate::delivery::links::is_github_key(&project.key);
    let sources = if field("release_source").is_some()
        || field("deploy_source").is_some()
        || field("tag_pattern").is_some()
        || field("required_environment").is_some()
    {
        let release = match field("release_source") {
            None => current.release_source,
            Some(v) => match super::signals::parse_release(v, github) {
                Some(r) => r,
                None => {
                    return Ok((StatusCode::BAD_REQUEST, "Unknown release source.").into_response());
                }
            },
        };
        let deploy = match field("deploy_source") {
            None => current.deploy_source,
            Some(v) => match super::signals::parse_deploy(v, github) {
                Some(d) => d,
                None => {
                    return Ok((StatusCode::BAD_REQUEST, "Unknown deploy source.").into_response());
                }
            },
        };
        let environment = field("required_environment")
            .map(str::trim)
            .unwrap_or(&current.required_environment)
            .to_string();
        if let Err(e) = crate::delivery::signal::check_environment(&environment) {
            return Ok((StatusCode::BAD_REQUEST, format!("Required {e}.")).into_response());
        }
        // A blank prefix clears it; a form without the field keeps it.
        let tag_pattern = match field("tag_pattern").map(str::trim) {
            None => current.tag_pattern.clone(),
            Some("") => None,
            Some(p) => Some(p.to_string()),
        };
        if let Some(p) = &tag_pattern
            && let Err(e) = crate::delivery::signal::check_tag_pattern(p)
        {
            return Ok((StatusCode::BAD_REQUEST, format!("The {e}.")).into_response());
        }
        Some((release, deploy, tag_pattern, environment))
    } else {
        None
    };
    if let Some((release, deploy, tag_pattern, environment)) = &sources
        && let Err(e) = state
            .delivery
            .set_sources(
                &project,
                *release,
                *deploy,
                tag_pattern.as_deref(),
                environment,
            )
            .await
    {
        return Err(UiError::Internal(e.to_string()));
    }
    let back =
        super::projects::project_back(field("back").unwrap_or_default(), "/ui/projects".into());
    match state.delivery.set_stages(&project, stages).await {
        Ok(_) => Ok(see_other(&back)),
        Err(DeliveryError::Store(StoreError::NotFound(_))) => {
            Err(UiError::NotFound("No such project."))
        }
        Err(DeliveryError::Store(e)) => Err(e.into()),
        Err(e) => Err(UiError::Internal(e.to_string())),
    }
}

/// `POST /ui/projects/{id}/released-off`: the No releases card's Turn off Released. Drops
/// the Released stage (`DeliveryService::released_off`), so the merged tasks move on by the
/// stage rules; already off, nothing changes. Back to Needs you, else the project's delivery.
pub async fn released_off(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<AutonomyOffForm>,
) -> UiResult<Response> {
    let id: ProjectId = id
        .parse()
        .map_err(|_| UiError::NotFound("No such project."))?;
    let project = state
        .store
        .get_project(id)
        .await?
        .ok_or(UiError::NotFound("No such project."))?;
    state
        .delivery
        .released_off(&project)
        .await
        .map_err(|e| UiError::Internal(e.to_string()))?;
    Ok(match form.back.as_str() {
        back if needs_return(back).is_some() => back_to_needs(back),
        _ => see_other(&format!("/ui/projects/{id}#delivery")),
    })
}

#[derive(Deserialize)]
pub struct WakePauseForm {
    /// `on` pauses wake-ups; anything else resumes them.
    #[serde(default)]
    pause: String,
}

/// The wake-up kill switch. Resuming places the work that queued up meanwhile.
pub async fn set_wake_paused(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Form(form): Form<WakePauseForm>,
) -> UiResult<Response> {
    state
        .messages
        .set_wake_paused(form.pause == "on")
        .await
        .map_err(message_error)?;
    // Back to the page the toggle was used on (its bar now shows the new state).
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let back = super::same_origin_back(&headers, host).unwrap_or_else(|| "/ui/".into());
    Ok(see_other(&back))
}

/// "Move tasks and history to it": adopts the git remote a local project's folder now has
/// (renames the project, or merges it into the existing one), then shows the page of the
/// project it became.
pub async fn adopt_project(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> UiResult<Response> {
    let id: ProjectId = id
        .parse()
        .map_err(|_| UiError::NotFound("No such project."))?;
    match state.adopt_project(id).await {
        Ok(Adoption::Renamed(p) | Adoption::Merged(p)) => {
            Ok(see_other(&format!("/ui/projects/{}", p.id)))
        }
        Err(StoreError::NotFound(_)) => Err(UiError::NotFound(
            "No local project with a git remote to move to.",
        )),
        Err(e) => Err(e.into()),
    }
}

#[derive(Deserialize)]
pub struct MoveProjectForm {
    /// The project to move into (its id).
    #[serde(default)]
    target: String,
}

/// `POST /ui/projects/{id}/move` (`csrf`, `target`): "Move into another project…" merges
/// local project `id` into the git project `target` (see `IdentityService::move_into`),
/// then shows the target's page.
pub async fn move_project(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<MoveProjectForm>,
) -> UiResult<Response> {
    let id: ProjectId = id
        .parse()
        .map_err(|_| UiError::NotFound("No such project."))?;
    let target: ProjectId = form
        .target
        .trim()
        .parse()
        .map_err(|_| UiError::Invalid("Choose a project to move into.".into()))?;
    match state.move_project(id, target).await {
        Ok(into) => Ok(see_other(&format!("/ui/projects/{}", into.id))),
        Err(StoreError::NotFound("target project")) => Err(UiError::Invalid(
            "Choose another git project to move into: that one is local, gone, or this project \
             itself."
                .into(),
        )),
        Err(StoreError::NotFound(_)) => Err(UiError::NotFound(
            "Only a local project can be moved, and this one is not (or it was moved already).",
        )),
        Err(e) => Err(e.into()),
    }
}

#[derive(Deserialize)]
pub struct RenameHostForm {
    #[serde(default)]
    host: String,
}

/// `POST /ui/tokens/{id}/rename-host` (`csrf`, `host`): renames the machine that uses token
/// `id` (see `HostService::rename`). Its local config keeps the old name until someone runs
/// `axl host rename` there or sets `host` in its config; the old name still resolves to the
/// renamed agents meanwhile.
pub async fn rename_host(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<RenameHostForm>,
) -> UiResult<Response> {
    use crate::service::hosts::HostError;
    let id = live_token_id(&state, &id).await?;
    match state.hosts.rename(id, &form.host).await {
        Ok(_) => Ok(see_other(&format!("/ui/tokens#token-{id}"))),
        Err(HostError::Taken(why)) => Err(UiError::Conflict(capitalise(&why))),
        Err(HostError::Invalid(why)) => Err(UiError::Invalid(capitalise(&why))),
        Err(HostError::Unreachable(why)) => Err(UiError::Conflict(capitalise(&why))),
        Err(HostError::Store(e)) => Err(e.into()),
    }
}

/// Resolve an active token listed by this UI's scope.
async fn live_token_id(state: &AppState, id: &str) -> UiResult<TokenId> {
    let id: TokenId = id
        .parse()
        .map_err(|_| UiError::NotFound("No such token."))?;
    let live = state
        .auth
        .list()
        .await
        .map_err(|e| UiError::Internal(e.to_string()))?
        .into_iter()
        .any(|t| t.id == id && t.revoked_at.is_none());
    if !live {
        return Err(UiError::NotFound("No such token."));
    }
    Ok(id)
}

#[derive(Deserialize)]
pub struct TokenScopeForm {
    #[serde(default)]
    scope_id: String,
}

impl TokenScopeForm {
    fn scope_id(&self) -> UiResult<ScopeId> {
        self.scope_id
            .trim()
            .parse()
            .map_err(|_| UiError::Invalid("Enter a valid scope ID.".into()))
    }
}

pub async fn grant_token_scope(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<TokenScopeForm>,
) -> UiResult<Response> {
    let id = live_token_id(&state, &id).await?;
    let scope = form.scope_id()?;
    token_scope_response(id, state.auth.grant(id, scope).await)
}

pub async fn revoke_token_scope(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<TokenScopeForm>,
) -> UiResult<Response> {
    let id = live_token_id(&state, &id).await?;
    let scope = form.scope_id()?;
    match state.auth.ungrant(id, scope).await {
        Ok(false) => Err(UiError::NotFound(
            "This token does not have that scope grant.",
        )),
        result => token_scope_response(id, result),
    }
}

fn token_scope_response(id: TokenId, result: Result<bool, AuthError>) -> UiResult<Response> {
    match result {
        Ok(_) => Ok(see_other(&format!("/ui/tokens#token-{id}"))),
        Err(AuthError::Store(StoreError::NotFound("token"))) => {
            Err(UiError::NotFound("No such token."))
        }
        Err(AuthError::Store(StoreError::NotFound("scope"))) => {
            Err(UiError::NotFound("No such scope."))
        }
        Err(AuthError::Store(StoreError::LastGrant)) => Err(UiError::Conflict(
            "This is the token's last scope. Revoke the token to remove its access.".into(),
        )),
        Err(e) => Err(UiError::Internal(e.to_string())),
    }
}

pub async fn revoke_token(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> UiResult<Response> {
    let id: TokenId = id
        .parse()
        .map_err(|_| UiError::NotFound("No such token."))?;
    match state.auth.revoke(id).await {
        Ok(()) => Ok(see_other("/ui/tokens")),
        Err(AuthError::Store(StoreError::NotFound(_))) => Err(UiError::NotFound("No such token.")),
        Err(e) => Err(UiError::Internal(e.to_string())),
    }
}

#[derive(Deserialize)]
pub struct StallForm {
    #[serde(default)]
    back: String,
}

/// The stall a Needs-you action names (`task` or `delegation`, and its id).
fn stall_target(kind: &str, id: &str) -> UiResult<(crate::store::StallKind, uuid::Uuid)> {
    let kind = kind
        .parse()
        .map_err(|_| UiError::NotFound("No such stalled work."))?;
    let id = id
        .parse()
        .map_err(|_| UiError::NotFound("No such stalled work."))?;
    Ok((kind, id))
}

fn stall_error(e: crate::service::stalls::StallError) -> UiError {
    use crate::service::stalls::StallError;
    match e {
        StallError::Store(e) => e.into(),
        StallError::Message(e) => message_error(e),
        StallError::Task(e) => task_error(e),
        e @ (StallError::NoDelegation | StallError::NotOpen) => UiError::Invalid(e.to_string()),
    }
}

pub(super) fn back_to_needs(back: &str) -> Response {
    see_other(&needs_return(back).unwrap_or_else(|| "/ui/board#needs-you".into()))
}

/// "Re-dispatch from the saved brief" on a stalled delegation: a high-importance note to its
/// agent naming `delegation_get <id>`.
pub async fn stall_redispatch(
    State(state): State<AppState>,
    Path((kind, id)): Path<(String, String)>,
    Form(form): Form<StallForm>,
) -> UiResult<Response> {
    let (kind, id) = stall_target(&kind, &id)?;
    if kind != crate::store::StallKind::Delegation {
        return Err(UiError::Invalid(
            "Only a delegation has a saved brief to dispatch again.".into(),
        ));
    }
    crate::service::stalls::redispatch(
        &*state.store,
        &state.messages,
        id.into(),
        state.clock.now(),
    )
    .await
    .map_err(stall_error)?;
    Ok(back_to_needs(&form.back))
}

/// "Release" on stalled work: a task is force released, a delegation marked lost.
pub async fn stall_release(
    State(state): State<AppState>,
    Path((kind, id)): Path<(String, String)>,
    Form(form): Form<StallForm>,
) -> UiResult<Response> {
    let (kind, id) = stall_target(&kind, &id)?;
    crate::service::stalls::release(&*state.store, &state.tasks, kind, id, state.clock.now())
        .await
        .map_err(stall_error)?;
    Ok(back_to_needs(&form.back))
}

// ---------------------------------------------------------------- needs you: snooze, dismiss

#[derive(Deserialize)]
pub struct HideForm {
    #[serde(default)]
    key: String,
    #[serde(default)]
    fingerprint: String,
    /// A snooze preset (`needs::SNOOZES`) or `dismiss`.
    #[serde(default, rename = "for")]
    hide_for: String,
    #[serde(default)]
    back: String,
    /// The page the live counters are counted for (`#counters-page`), else `back`.
    #[serde(default)]
    counters_page: String,
}

/// **Snooze** (1 hour, 4 hours, tomorrow 09:00, 1 week) or **Dismiss** on a Needs you card:
/// hidden until then, or until its situation changes. Reply has no Dismiss (its Archive is
/// the inbox's). A card that changed since the page showed it is refused, so the human never
/// hides a situation they did not see.
///
/// With htmx the card goes in place (its button's `hx-swap="delete"`), and every counter of
/// the page comes back out of band (the top bar's, its kind's, Snoozed or Dismissed; from
/// the shared counts, no store read); every open tab gets them pushed too.
pub async fn needs_hide(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    headers: axum::http::HeaderMap,
    Form(form): Form<HideForm>,
) -> UiResult<Response> {
    let done = hide_one(&state, &form).await;
    let change = match &done {
        Ok((_, need)) => super::transport::Change::Hide {
            key: &form.key,
            need: *need,
            snooze: form.hide_for != "dismiss",
        },
        Err(_) => super::transport::Change::None,
    };
    super::transport::answer_item_with_counters(
        &state,
        &session,
        &headers,
        counters_page(&form.counters_page, &form.back),
        done.map(|(res, _)| res),
        change,
        String::new(),
    )
    .await
}

/// Hides the card; answers with the no-JS redirect and the card's kind.
async fn hide_one(state: &AppState, form: &HideForm) -> UiResult<(Response, super::needs::Need)> {
    let need = hide_card(state, &form.key, &form.fingerprint, &form.hide_for).await?;
    Ok((back_to_needs(&form.back), need))
}

/// Snoozes (`hide_for`: a `needs::SNOOZES` preset) or dismisses (`dismiss`) the Needs you
/// card `key` while it is still the situation `fingerprint` the human saw (409 otherwise),
/// recording it in the history of the task it is about. The card's kind. Shared by the UI
/// and `POST /v1/operator/needs/hide`.
pub(crate) async fn hide_card(
    state: &AppState,
    key: &str,
    fingerprint: &str,
    hide_for: &str,
) -> UiResult<super::needs::Need> {
    use super::needs::{Need, card_by_key, local_minute, snooze_until};
    let until = match hide_for {
        "dismiss" => None,
        preset => Some(
            snooze_until(&*state.clock, preset)
                .ok_or_else(|| UiError::Invalid("Snooze for 1h, 4h, tomorrow or 1w.".into()))?,
        ),
    };
    // Only this card is built (its own builder, its own tasks), not every card.
    let card = card_by_key(state, key)
        .await?
        .ok_or_else(|| UiError::Conflict("That card no longer needs you.".into()))?;
    if card.fingerprint != fingerprint {
        return Err(UiError::Conflict(
            "That card changed since the page showed it; look at it again.".into(),
        ));
    }
    if until.is_none() && card.need == Need::Reply {
        return Err(UiError::Invalid(
            "A reply is archived, not dismissed: use Archive, or snooze it.".into(),
        ));
    }
    let now = state.clock.now();
    let note = match until {
        Some(u) => format!(
            "Snoozed in Needs you ({}) until {}",
            card.need.label(),
            local_minute(&*state.clock, u)
        ),
        None => format!(
            "Dismissed from Needs you ({}) until its situation changes",
            card.need.label()
        ),
    };
    let event = card.about.map(|task| crate::domain::TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: task,
        at: now,
        actor: Actor::Human,
        kind: crate::domain::TaskEventKind::NeedsYouHidden,
        note: Some(note),
        payload: Some(serde_json::json!({
            "card": card.key,
            "need": card.need.key(),
            "until": until.and_then(|u| u.format(&time::format_description::well_known::Rfc3339).ok()),
        })),
    });
    state
        .store
        .set_needs_you_hide(
            &crate::store::NeedsYouHide {
                card_key: card.key.clone(),
                fingerprint: card.fingerprint.clone(),
                until,
                created_at: now,
            },
            event.as_ref(),
        )
        .await?;
    // A hide publishes no event: the shared counts are stale and the open tabs get new ones.
    state.ui.pulse.invalidate();
    Ok(card.need)
}

#[derive(Deserialize)]
pub struct UnhideForm {
    #[serde(default)]
    key: String,
    #[serde(default)]
    back: String,
    /// The page the live counters are counted for (`#counters-page`), else `back`.
    #[serde(default)]
    counters_page: String,
}

/// **Unsnooze** or **Restore** on the Needs you page: the card shows again now. Nothing to
/// undo (already back) is not an error.
///
/// With htmx the row goes in place and the page's counters come back out of band; the card
/// itself returns with the page's re-fetch (`needs-changed`, pushed after the change).
pub async fn needs_unhide(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    headers: axum::http::HeaderMap,
    Form(form): Form<UnhideForm>,
) -> UiResult<Response> {
    let done = unhide_one(&state, &form).await;
    super::transport::answer_item_with_counters(
        &state,
        &session,
        &headers,
        counters_page(&form.counters_page, &form.back),
        done,
        super::transport::Change::Unhide { key: &form.key },
        String::new(),
    )
    .await
}

async fn unhide_one(state: &AppState, form: &UnhideForm) -> UiResult<Response> {
    unhide_card(state, &form.key).await?;
    Ok(back_to_needs(&form.back))
}

/// Shows the snoozed or dismissed card `key` again now, recording it in the history of the
/// task it is about. Nothing to undo is not an error. Shared by the UI and
/// `POST /v1/operator/needs/unhide`.
pub(crate) async fn unhide_card(state: &AppState, key: &str) -> UiResult<()> {
    let Some(hide) = state
        .store
        .needs_you_hides()
        .await?
        .into_iter()
        .find(|h| h.card_key == key)
    else {
        return Ok(());
    };
    let card = super::needs::card_by_key(state, &hide.card_key).await?;
    let event = card.as_ref().and_then(|c| {
        let task = c.about?;
        Some(crate::domain::TaskEvent {
            id: uuid::Uuid::now_v7(),
            task_id: task,
            at: state.clock.now(),
            actor: Actor::Human,
            kind: crate::domain::TaskEventKind::NeedsYouRestored,
            note: Some(format!(
                "{} in Needs you ({})",
                if hide.until.is_some() {
                    "Unsnoozed"
                } else {
                    "Restored"
                },
                c.need.label()
            )),
            payload: Some(serde_json::json!({ "card": c.key, "need": c.need.key() })),
        })
    });
    state
        .store
        .clear_needs_you_hide(&hide.card_key, event.as_ref())
        .await?;
    state.ui.pulse.invalidate();
    Ok(())
}

// ---------------------------------------------------------------- session handoff

#[derive(Deserialize, Default)]
pub struct HandoffForm {
    #[serde(default)]
    back: String,
}

/// **Hand off** on a live agent row: asks that session for a session handoff (trigger
/// `human`). A refusal (not live, OpenCode, one already live) comes back in words.
pub async fn hand_off(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<HandoffForm>,
) -> UiResult<Response> {
    let session: crate::domain::SessionId = id.parse().map_err(|_| UiError::NotFound("session"))?;
    let requested = state
        .handoff
        .request(
            session,
            crate::domain::HandoffTrigger::Human,
            crate::domain::HandoffBy::Human,
            None,
        )
        .await?;
    match requested {
        Ok(_) => Ok(see_other(handoff_page_back(&form.back).unwrap_or("/ui/"))),
        Err(e) => Err(UiError::Conflict(e.message())),
    }
}

/// **Cancel handoff** (agent row, Needs you card).
pub async fn cancel_handoff(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<HandoffForm>,
) -> UiResult<Response> {
    let id: crate::domain::HandoffId = id.parse().map_err(|_| UiError::NotFound("handoff"))?;
    if state
        .handoff
        .cancel(id, "Cancelled by the owner")
        .await?
        .is_none()
    {
        return Err(UiError::Conflict("That handoff has already ended.".into()));
    }
    Ok(match handoff_page_back(&form.back) {
        Some(page) => see_other(page),
        None => back_to_needs(&form.back),
    })
}

#[derive(Deserialize)]
pub struct CancelLimitContinueForm {
    wait_id: String,
}

/// Cancels the reset continuation shown on the task held by its session.
pub async fn cancel_limit_continue(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<CancelLimitContinueForm>,
) -> UiResult<Response> {
    let id: TaskId = id.parse().map_err(|_| UiError::NotFound("No such task."))?;
    cancel_limit_continue_of(&state, id, &form.wait_id).await?;
    Ok(see_other(&format!("/ui/tasks/{id}")))
}

/// Cancels the task's owner session's reset continuation `wait_id`. Shared with the
/// operator API.
pub(crate) async fn cancel_limit_continue_of(
    state: &AppState,
    id: TaskId,
    wait_id: &str,
) -> UiResult<()> {
    let task = state
        .store
        .get_task(id)
        .await?
        .ok_or(UiError::NotFound("No such task."))?;
    let session = task
        .owner_session_id
        .ok_or(UiError::Conflict("This task has no owning session.".into()))?;
    if !state
        .store
        .cancel_limit_continue(session, wait_id, state.clock.now())
        .await?
    {
        return Err(UiError::Conflict(
            "That continuation has already ended.".into(),
        ));
    }
    Ok(())
}

/// A task or handoff page the form came from (`/ui/tasks/<id>`, `/ui/handoffs/<id>`), to go
/// back to; anything else is not a page these actions return to.
fn handoff_page_back(back: &str) -> Option<&str> {
    let id = back
        .strip_prefix("/ui/tasks/")
        .or_else(|| back.strip_prefix("/ui/handoffs/"))?;
    (!id.is_empty() && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')).then_some(back)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_parse_by_kind() {
        let id = uuid::Uuid::now_v7();
        assert_eq!(
            address("project", &id.to_string()).unwrap(),
            Address::Project(id.into())
        );
        assert!(address("session", &id.to_string()).is_err());
        assert!(address("agent", "nope").is_err());
        assert_eq!(capitalise("cannot move"), "Cannot move.");
    }

    #[test]
    fn quick_reply_leads_the_typed_text() {
        assert_eq!(reply_body("", "typed".into()), "typed");
        assert_eq!(reply_body("Yes", " \n ".into()), "Yes");
        assert_eq!(reply_body(" Yes ", "and more".into()), "Yes\n\nand more");
    }

    #[test]
    fn nesting_limit_is_rendered_as_an_invalid_task_action() {
        let error = task_error(TaskError::TaskNestingLimit(4));
        assert!(matches!(
            error,
            UiError::Invalid(message)
                if message == "Agents may create task trees only through depth 4; ask the owner to raise `work.task_nesting_limit`."
        ));
    }
}
