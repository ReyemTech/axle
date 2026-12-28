//! The operator routes' handlers. Each calls the service code the web UI's action calls, as
//! the human (`Actor::Human` / `Caller::Human`); `super::require_operator` has set
//! `HUMAN_VIA`, so what it writes records the device's token. Errors are
//! `{"error": "<words or code>"}`: 404 for an unknown id, 422 for a value the action cannot
//! use, 409 when the state does not allow it, with the codes `plan_changed`,
//! `request_changed` and `card_changed` when what you read has changed (nothing was done).

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::{Extension, Json};

use super::Operator;
use super::views::*;
use crate::domain::{
    AgentId, Importance, MessageId, Priority, Project, ProjectId, TaskId, TaskStatus,
};
use crate::http::scope::RequestScope;
use crate::http::{ApiError, AppState};
use crate::service::messages::{MessageError, NewMessage};
use crate::service::tasks::{Caller, HumanTask, TaskError};
use crate::settings::SettingScope;
use crate::store::{InboxFilter, StoreError, TaskFilter, UsageFilter, UsageGroup};
use crate::ui::views::UiError;

pub(super) type ApiResult<T> = Result<Json<T>, ApiError>;

impl From<UiError> for ApiError {
    fn from(e: UiError) -> Self {
        match e {
            UiError::NotFound(m) => ApiError::new(StatusCode::NOT_FOUND, m),
            UiError::Invalid(m) => ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, m),
            UiError::BadRequest(m) => ApiError::new(StatusCode::BAD_REQUEST, m),
            UiError::Conflict(m) => ApiError::new(StatusCode::CONFLICT, m),
            UiError::Internal(m) => ApiError::internal(m),
        }
    }
}

fn conflict(code: &str) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, code)
}

fn not_found(what: &str) -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, format!("unknown {what}"))
}

fn invalid(why: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, why)
}

/// A task action's refusal; the stale guards by their codes, the rest as the UI words them.
fn task_err(e: TaskError) -> ApiError {
    match e {
        TaskError::NotFound => not_found("task"),
        TaskError::PlanChanged => conflict("plan_changed"),
        TaskError::RequestChanged => conflict("request_changed"),
        e => crate::ui::actions::task_error(e).into(),
    }
}

fn message_err(e: MessageError) -> ApiError {
    crate::ui::actions::message_error(e).into()
}

fn body<T>(b: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    b.map(|Json(t)| t)
        .map_err(|r| ApiError::new(StatusCode::BAD_REQUEST, r.body_text()))
}

fn parse<T: std::str::FromStr>(raw: &str, what: &str) -> Result<T, ApiError> {
    raw.trim().parse().map_err(|_| not_found(what))
}

fn opt_word<T: std::str::FromStr>(raw: Option<&str>, what: &str) -> Result<Option<T>, ApiError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(s) => s
            .parse()
            .map(Some)
            .map_err(|_| invalid(format!("unknown {what} {s:?}"))),
    }
}

/// A project by its id or its key.
async fn project(state: &AppState, raw: &str) -> Result<Project, ApiError> {
    let raw = raw.trim();
    let found = match raw.parse::<ProjectId>() {
        Ok(id) => state.store.get_project(id).await,
        Err(_) => state.store.get_project_by_key(raw).await,
    };
    found
        .map_err(ApiError::internal)?
        .ok_or_else(|| not_found("project"))
}

async fn task_view(state: &AppState, id: TaskId) -> ApiResult<TaskView> {
    let task = state
        .store
        .get_task(id)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| not_found("task"))?;
    Ok(Json(TaskView::from(&task)))
}

fn importance(raw: Option<&str>) -> Result<Importance, ApiError> {
    Ok(opt_word(raw, "importance")?.unwrap_or(Importance::Normal))
}

fn required(text: &str) -> Result<(), ApiError> {
    if text.trim().is_empty() {
        return Err(invalid("a message needs some text"));
    }
    Ok(())
}

// ---------------------------------------------------------------- reads

pub(super) async fn me(
    Extension(op): Extension<Operator>,
    Extension(RequestScope(scope)): Extension<RequestScope>,
) -> ApiResult<Me> {
    Ok(Json(Me {
        token_id: op.token.to_string(),
        label: op.label,
        role: op.role.map(|r| r.as_str().into()),
        scope: ScopeRef {
            id: scope.id,
            name: scope.name,
        },
    }))
}

pub(super) async fn projects(State(state): State<AppState>) -> ApiResult<Projects> {
    let projects = state
        .store
        .list_projects()
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(Projects {
        projects: projects.iter().map(ProjectView::from).collect(),
    }))
}

pub(super) async fn tasks(
    State(state): State<AppState>,
    Query(q): Query<TasksQuery>,
) -> ApiResult<Tasks> {
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let filter = TaskFilter {
        project: match q.project.as_deref() {
            Some(p) => Some(project(&state, p).await?.id),
            None => None,
        },
        status: opt_word::<TaskStatus>(q.status.as_deref(), "status")?,
        priority: opt_word::<Priority>(q.priority.as_deref(), "priority")?,
        title: q.title.filter(|t| !t.trim().is_empty()),
        after: match q.after.as_deref() {
            Some(a) => Some(parse(a, "task")?),
            None => None,
        },
        limit: Some(limit + 1),
        ..TaskFilter::default()
    };
    let mut tasks = state
        .store
        .list_tasks(&filter)
        .await
        .map_err(ApiError::internal)?;
    let more = tasks.len() > limit as usize;
    tasks.truncate(limit as usize);
    Ok(Json(Tasks {
        next: more
            .then(|| tasks.last().map(|t| t.id.to_string()))
            .flatten(),
        tasks: tasks.iter().map(TaskView::from).collect(),
    }))
}

pub(super) async fn task(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<TaskDetail> {
    let id: TaskId = parse(&id, "task")?;
    let task = state
        .store
        .get_task(id)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| not_found("task"))?;
    let events = state
        .store
        .task_events_page(id, None, None, 100)
        .await
        .map_err(ApiError::internal)?;
    let devices: std::collections::HashMap<_, _> = state
        .store
        .human_event_devices(id)
        .await
        .map_err(ApiError::internal)?
        .into_iter()
        .collect();
    let thread = state.messages.thread(id).await.map_err(message_err)?;
    let plan = crate::ui::needs::latest_plan(&state, id)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(TaskDetail {
        task: TaskView::from(&task),
        plan: plan.as_ref().map(MessageView::from),
        events: events
            .iter()
            .map(|e| EventView::new(e, devices.get(&e.id).cloned()))
            .collect(),
        thread: thread.iter().map(MessageView::from).collect(),
    }))
}

pub(super) async fn needs(State(state): State<AppState>) -> ApiResult<Needs> {
    let cards = crate::ui::needs::shown(&state)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(Needs {
        needs: cards
            .into_iter()
            .map(|c| {
                let stale = c.question.as_ref().is_some_and(|q| q.stale);
                let question = c.question;
                NeedView {
                    need: c.need.key().into(),
                    label: c.need.label().into(),
                    decision: c.class == crate::ui::needs::Class::Decision,
                    task_id: c.subject.or(c.about).map(|t| t.to_string()),
                    project_key: c.project.map(|p| p.key),
                    key: c.key,
                    fingerprint: c.fingerprint,
                    title: c.title,
                    plan_id: c.plan_id,
                    message_id: c.message_id,
                    request_version: c.request_version,
                    preview: c.preview,
                    since: c.since,
                    ask: question.as_ref().map(|q| q.ask.clone()),
                    options: question
                        .as_ref()
                        .map_or_else(Vec::new, |q| q.options.clone()),
                    question_revision: question.as_ref().map(|q| q.revision),
                    stale_at: question.and_then(|q| q.stale_at),
                    stale,
                }
            })
            .collect(),
    }))
}

pub(super) async fn inbox(
    State(state): State<AppState>,
    Query(q): Query<InboxQuery>,
) -> ApiResult<Inbox> {
    let filter = InboxFilter {
        project: match q.project.as_deref() {
            Some(p) => Some(project(&state, p).await?.id),
            None => None,
        },
        limit: Some(q.limit.unwrap_or(100).clamp(1, 500)),
        ..InboxFilter::default()
    };
    let items = state
        .messages
        .human_inbox(filter)
        .await
        .map_err(message_err)?;
    Ok(Json(Inbox {
        messages: items
            .iter()
            .map(|i| MessageView::from(&i.message))
            .collect(),
    }))
}

pub(super) async fn chats(
    State(state): State<AppState>,
    Query(q): Query<ChatsQuery>,
) -> ApiResult<Chats> {
    let before = match q.before {
        Some(raw) => match raw.parse::<MessageId>() {
            Ok(id) => Some(id),
            Err(_) => return Ok(Json(Chats::default())),
        },
        None => None,
    };
    let agent = q
        .agent
        .as_deref()
        .map(str::parse::<AgentId>)
        .transpose()
        .map_err(|_| invalid("agent must be a UUID"))?;
    let page = crate::service::chat::direct_chats(&*state.store, agent, before, q.limit)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(page.into()))
}

pub(super) async fn settings(
    state: State<AppState>,
    Query(q): Query<ProjectQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    crate::http::v1::settings_get(
        state,
        Query(crate::http::v1::SettingsQuery { project: q.project }),
    )
    .await
}

pub(super) async fn autonomy(
    state: State<AppState>,
    Query(q): Query<ProjectQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    crate::http::v1::autonomy_get(
        state,
        Query(crate::http::v1::SettingsQuery { project: q.project }),
    )
    .await
}

pub(super) async fn usage(
    State(state): State<AppState>,
    Query(q): Query<UsageQuery>,
) -> ApiResult<Usage> {
    let from =
        state.clock.now() - time::Duration::days(i64::from(q.days.unwrap_or(7).clamp(1, 90)));
    let filter = UsageFilter {
        from: Some(from),
        ..UsageFilter::default()
    };
    let total = state
        .usage
        .summary(&filter, UsageGroup::Total)
        .await
        .map_err(ApiError::internal)?;
    let by_project = state
        .usage
        .summary(&filter, UsageGroup::Project)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(Usage {
        from: ts(from),
        total: total.first().map(UsageView::from),
        by_project: by_project.iter().map(UsageView::from).collect(),
    }))
}

pub(super) async fn stats(State(state): State<AppState>) -> ApiResult<Stats> {
    let mut tasks = std::collections::BTreeMap::new();
    for status in TaskStatus::ALL {
        let n = state
            .store
            .count_tasks(&TaskFilter {
                status: Some(status),
                ..TaskFilter::default()
            })
            .await
            .map_err(ApiError::internal)?;
        tasks.insert(status.as_str().to_string(), n);
    }
    let unread = state
        .messages
        .human_unread_count(None)
        .await
        .map_err(message_err)?;
    Ok(Json(Stats { tasks, unread }))
}

// ---------------------------------------------------------------- tasks

pub(super) async fn create_task(
    State(state): State<AppState>,
    b: Result<Json<CreateTask>, JsonRejection>,
) -> ApiResult<TaskView> {
    let b = body(b)?;
    let mut also = Vec::new();
    for p in &b.also {
        also.push(project(&state, p).await?.id);
    }
    let task = state
        .tasks
        .create_as_human(HumanTask {
            project: Some(project(&state, &b.project).await?.id),
            also,
            title: b.title,
            body: b.body,
            parent: match b.parent.as_deref().filter(|p| !p.trim().is_empty()) {
                Some(p) => Some(parse(p, "parent task")?),
                None => None,
            },
            plan_first: b.plan_first,
            start_now: b.start_now,
            backlog: b.backlog,
            priority: opt_word(b.priority.as_deref(), "priority")?,
            size: b.size,
            estimate_rationale: b.estimate_rationale,
            requirements: b.requirements,
        })
        .await
        .map_err(task_err)?;
    Ok(Json(TaskView::from(&task)))
}

pub(super) async fn post(
    State(state): State<AppState>,
    Path(id): Path<String>,
    b: Result<Json<Post>, JsonRejection>,
) -> ApiResult<MessageView> {
    let id: TaskId = parse(&id, "task")?;
    let b = body(b)?;
    required(&b.body)?;
    if state
        .store
        .get_task(id)
        .await
        .map_err(ApiError::internal)?
        .is_none()
    {
        return Err(not_found("task"));
    }
    let sent = state
        .messages
        .send(
            &crate::domain::Actor::Human,
            NewMessage {
                to: crate::domain::Address::Task(id),
                subject: b.subject.filter(|s| !s.trim().is_empty()),
                body: b.body,
                importance: importance(b.importance.as_deref())?,
                reply_to: None,
            },
        )
        .await
        .map_err(message_err)?;
    Ok(Json(MessageView::from(&sent)))
}

pub(super) async fn approve_plan(
    State(state): State<AppState>,
    Path(id): Path<String>,
    b: Result<Json<PlanApprove>, JsonRejection>,
) -> ApiResult<TaskView> {
    let id: TaskId = parse(&id, "task")?;
    let b = body(b)?;
    let plan: MessageId = b.plan.trim().parse().map_err(|_| invalid("bad plan id"))?;
    let task = state
        .tasks
        .approve_plan_choosing(
            id,
            plan,
            b.option.as_deref().unwrap_or_default(),
            b.note.as_deref().unwrap_or_default(),
            false,
        )
        .await
        .map_err(task_err)?;
    Ok(Json(TaskView::from(&task)))
}

pub(super) async fn request_plan_changes(
    State(state): State<AppState>,
    Path(id): Path<String>,
    b: Result<Json<PlanChanges>, JsonRejection>,
) -> ApiResult<TaskView> {
    let id: TaskId = parse(&id, "task")?;
    let b = body(b)?;
    let plan: MessageId = b.plan.trim().parse().map_err(|_| invalid("bad plan id"))?;
    let task = state
        .tasks
        .request_plan_changes(id, plan, &b.note)
        .await
        .map_err(task_err)?;
    Ok(Json(TaskView::from(&task)))
}

pub(super) async fn approve_request(
    State(state): State<AppState>,
    Path(id): Path<String>,
    b: Result<Json<RequestDecision>, JsonRejection>,
) -> ApiResult<TaskView> {
    let id: TaskId = parse(&id, "task")?;
    let b = body(b)?;
    let (task, _) = state
        .tasks
        .approve_request(id, b.version)
        .await
        .map_err(task_err)?;
    Ok(Json(TaskView::from(&task)))
}

pub(super) async fn decline_request(
    State(state): State<AppState>,
    Path(id): Path<String>,
    b: Result<Json<RequestDecision>, JsonRejection>,
) -> ApiResult<TaskView> {
    let id: TaskId = parse(&id, "task")?;
    let b = body(b)?;
    let task = state
        .tasks
        .decline_request(id, b.version, b.note.as_deref())
        .await
        .map_err(task_err)?;
    Ok(Json(TaskView::from(&task)))
}

pub(super) async fn reply_request(
    State(state): State<AppState>,
    Path(id): Path<String>,
    b: Result<Json<RequestReply>, JsonRejection>,
) -> ApiResult<MessageView> {
    let id: TaskId = parse(&id, "task")?;
    let b = body(b)?;
    required(&b.body)?;
    let sent = state
        .messages
        .reply_to_request(id, b.version, b.body)
        .await
        .map_err(|e| match e {
            MessageError::NotFound("task") => not_found("task"),
            MessageError::RequestChanged => conflict("request_changed"),
            e => message_err(e),
        })?;
    Ok(Json(MessageView::from(&sent)))
}

pub(super) async fn start(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<TaskView> {
    let id: TaskId = parse(&id, "task")?;
    state.tasks.start(id).await.map_err(task_err)?;
    task_view(&state, id).await
}

pub(super) async fn plan_this(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<TaskView> {
    let id: TaskId = parse(&id, "task")?;
    let task = state.tasks.plan_this(id).await.map_err(task_err)?;
    Ok(Json(TaskView::from(&task)))
}

pub(super) async fn to_backlog(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<TaskView> {
    let id: TaskId = parse(&id, "task")?;
    let task = state.tasks.move_to_backlog(id).await.map_err(task_err)?;
    Ok(Json(TaskView::from(&task)))
}

pub(super) async fn set_priority(
    State(state): State<AppState>,
    Path(id): Path<String>,
    b: Result<Json<SetPriority>, JsonRejection>,
) -> ApiResult<TaskView> {
    let id: TaskId = parse(&id, "task")?;
    let priority = opt_word::<Priority>(Some(&body(b)?.priority), "priority")?
        .ok_or_else(|| invalid("priority is low, normal, high or urgent"))?;
    let task = state
        .tasks
        .set_priority(Caller::Human, id, priority)
        .await
        .map_err(task_err)?;
    Ok(Json(TaskView::from(&task)))
}

pub(super) async fn cancel(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<TaskView> {
    let id: TaskId = parse(&id, "task")?;
    let task = state
        .tasks
        .cancel(Caller::Human, id)
        .await
        .map_err(task_err)?;
    Ok(Json(TaskView::from(&task)))
}

/// Marks a finished task seen; a task that is not done is left as it is.
pub(super) async fn ack(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<TaskView> {
    let id: TaskId = parse(&id, "task")?;
    state.tasks.ack_done(&[id]).await.map_err(task_err)?;
    task_view(&state, id).await
}

// ---------------------------------------------------------------- messages and needs

pub(super) async fn send_message(
    State(state): State<AppState>,
    b: Result<Json<SendMessage>, JsonRejection>,
) -> ApiResult<MessageView> {
    let b = body(b)?;
    required(&b.body)?;
    let (kind, id) = b.to.split_once(':').unwrap_or(("", ""));
    let to = crate::ui::actions::address(kind, id)?;
    let reply_to = match b.reply_to.as_deref().filter(|r| !r.trim().is_empty()) {
        Some(r) => Some(parse(r, "message")?),
        None => None,
    };
    let sent = state
        .messages
        .send_as_human(NewMessage {
            to,
            subject: b.subject.filter(|s| !s.trim().is_empty()),
            body: b.body,
            importance: importance(b.importance.as_deref())?,
            reply_to,
        })
        .await
        .map_err(message_err)?;
    Ok(Json(MessageView::from(&sent)))
}

pub(super) async fn archive(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Done> {
    let id: MessageId = parse(&id, "message")?;
    state
        .messages
        .ack(Caller::Human, &[id])
        .await
        .map_err(message_err)?;
    Ok(Json(Done { ok: true }))
}

pub(super) async fn needs_hide(
    State(state): State<AppState>,
    b: Result<Json<NeedsHide>, JsonRejection>,
) -> ApiResult<Done> {
    let b = body(b)?;
    crate::ui::actions::hide_card(&state, &b.key, &b.fingerprint, &b.hide_for)
        .await
        .map_err(|e| match e {
            UiError::Conflict(_) => conflict("card_changed"),
            e => e.into(),
        })?;
    Ok(Json(Done { ok: true }))
}

pub(super) async fn needs_unhide(
    State(state): State<AppState>,
    b: Result<Json<NeedsUnhide>, JsonRejection>,
) -> ApiResult<Done> {
    crate::ui::actions::unhide_card(&state, &body(b)?.key).await?;
    Ok(Json(Done { ok: true }))
}

pub(super) async fn answer_human_question(
    State(state): State<AppState>,
    Path(id): Path<String>,
    b: Result<Json<HumanQuestionAnswer>, JsonRejection>,
) -> ApiResult<TaskView> {
    let id: TaskId = parse(&id, "task")?;
    let b = body(b)?;
    let task = state
        .tasks
        .answer_human_question(id, b.revision, &b.answer, b.note.as_deref())
        .await
        .map_err(task_err)?;
    Ok(Json(TaskView::from(&task)))
}

// ---------------------------------------------------------------- settings and autonomy

pub(super) async fn wake_paused(State(state): State<AppState>) -> ApiResult<WakePauseState> {
    let settings = state
        .store
        .server_settings()
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(WakePauseState {
        paused: settings.wake_paused,
    }))
}

pub(super) async fn wake_pause(
    State(state): State<AppState>,
    b: Result<Json<WakePause>, JsonRejection>,
) -> ApiResult<Done> {
    state
        .messages
        .set_wake_paused(body(b)?.paused)
        .await
        .map_err(message_err)?;
    Ok(Json(Done { ok: true }))
}

async fn setting_scope(state: &AppState, project: Option<&str>) -> Result<SettingScope, ApiError> {
    Ok(match project.map(str::trim).filter(|p| !p.is_empty()) {
        None => SettingScope::User,
        Some(p) => SettingScope::Project(self::project(state, p).await?.id),
    })
}

async fn write_setting(
    state: &AppState,
    project: Option<&str>,
    key: &str,
    value: Option<&serde_json::Value>,
) -> ApiResult<SettingWritten> {
    use crate::service::settings::{SettingsError, write};
    let scope = setting_scope(state, project).await?;
    let w = write(
        &*state.store,
        &state.bus,
        state.clock.now(),
        scope,
        key,
        value,
    )
    .await
    .map_err(|e| match e {
        SettingsError::Invalid(e) => invalid(format!("not saved: {e}")),
        SettingsError::Store(StoreError::NotFound(_)) => not_found("project"),
        SettingsError::Store(e) => ApiError::internal(e),
    })?;
    Ok(Json(SettingWritten {
        key: w.spec.key.into(),
        changed: w.changed,
        previous: w.previous,
    }))
}

pub(super) async fn set_setting(
    State(state): State<AppState>,
    b: Result<Json<SettingSet>, JsonRejection>,
) -> ApiResult<SettingWritten> {
    let b = body(b)?;
    write_setting(&state, b.project.as_deref(), &b.key, Some(&b.value)).await
}

pub(super) async fn reset_setting(
    State(state): State<AppState>,
    b: Result<Json<SettingReset>, JsonRejection>,
) -> ApiResult<SettingWritten> {
    let b = body(b)?;
    write_setting(&state, b.project.as_deref(), &b.key, None).await
}

pub(super) async fn autonomy_off(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Done> {
    let p = project(&state, &id).await?;
    state
        .autonomy
        .turn_off(p.id)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(Done { ok: true }))
}

pub(super) async fn autonomy_wake_now(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Done> {
    let p = project(&state, &id).await?;
    state
        .autonomy
        .wake_now(p.id)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(Done { ok: true }))
}

// ---------------------------------------------------------------- owner

pub(super) async fn devices(State(state): State<AppState>) -> ApiResult<Devices> {
    let tokens = state
        .auth
        .operator_tokens()
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(Devices {
        devices: tokens
            .iter()
            .map(|t| Device {
                id: t.info.id.to_string(),
                label: t.info.label.clone(),
                role: t.role.map(|r| r.as_str().into()),
                created_at: ts(t.info.created_at),
                last_used_at: t.info.last_used_at.map(ts),
            })
            .collect(),
    }))
}

/// Revokes a paired device: only a live operator token granted this scope, never an
/// agent's or a node's (404).
pub(super) async fn revoke_device(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Done> {
    let id = parse(&id, "device")?;
    let paired = state
        .auth
        .operator_tokens()
        .await
        .map_err(ApiError::internal)?
        .iter()
        .any(|t| t.info.id == id);
    if !paired {
        return Err(not_found("device"));
    }
    state.auth.revoke(id).await.map_err(ApiError::internal)?;
    Ok(Json(Done { ok: true }))
}

pub(super) async fn rename_project(
    State(state): State<AppState>,
    Path(id): Path<String>,
    b: Result<Json<Rename>, JsonRejection>,
) -> ApiResult<ProjectView> {
    let p = project(&state, &id).await?;
    let name = crate::domain::clean_display_name(&body(b)?.display_name).map_err(invalid)?;
    state
        .store
        .rename_project(p.id, &name)
        .await
        .map_err(|e| match e {
            StoreError::NotFound(_) => not_found("project"),
            e => ApiError::internal(e),
        })?;
    Ok(Json(ProjectView::from(&project(&state, &id).await?)))
}

pub(super) async fn set_hidden(
    State(state): State<AppState>,
    Path(id): Path<String>,
    b: Result<Json<Hidden>, JsonRejection>,
) -> ApiResult<ProjectView> {
    let p = project(&state, &id).await?;
    crate::service::forge_projects::set_project_hidden(
        &*state.store,
        &state.bus,
        p.id,
        body(b)?.hidden,
        state.clock.now(),
    )
    .await
    .map_err(|e| match e {
        StoreError::NotFound(_) => not_found("project"),
        e => ApiError::internal(e),
    })?;
    Ok(Json(ProjectView::from(&project(&state, &id).await?)))
}
