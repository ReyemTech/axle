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
    AgentId, Importance, MessageId, Priority, Project, ProjectId, SessionId, TaskId, TaskStatus,
};
use crate::http::scope::RequestScope;
use crate::http::{ApiError, AppState};
use crate::service::messages::{MessageError, NewMessage};
use crate::service::tasks::{BulkAction, BulkOutcome, Caller, HumanTask, TaskError, bulk_ids};
use crate::settings::SettingScope;
use crate::store::{InboxFilter, StoreError, TaskFilter, UsageFilter, UsageGroup};

pub(super) type ApiResult<T> = Result<Json<T>, ApiError>;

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
        TaskError::SpecChangeStale => conflict("spec_change_changed"),
        e => crate::service::task_page::task_refusal(e).into(),
    }
}

impl From<crate::service::task_page::ActionError> for ApiError {
    fn from(e: crate::service::task_page::ActionError) -> Self {
        use crate::service::task_page::ActionError;
        match e {
            ActionError::NotFound(m) => ApiError::new(StatusCode::NOT_FOUND, m),
            ActionError::Invalid(m) => invalid(m),
            ActionError::Conflict(m) => conflict(&m),
            ActionError::Internal(m) => ApiError::internal(m),
            ActionError::Task(e) => task_err(e),
            ActionError::Store(e) => ApiError::internal(e),
        }
    }
}

fn message_err(e: MessageError) -> ApiError {
    crate::service::task_page::message_refusal(e).into()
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
    let plan = crate::service::task_page::latest_plan(&*state.store, id)
        .await
        .map_err(ApiError::internal)?;
    let projects = state
        .store
        .task_projects(id)
        .await
        .map_err(ApiError::internal)?;
    let related = state.tasks.related(id).await.map_err(task_err)?;
    let (limit_continue, handoff) = match task.owner_session_id {
        Some(session) => (
            state
                .store
                .limit_waits_for_session(session)
                .await
                .map_err(ApiError::internal)?
                .into_iter()
                .find(|w| {
                    w.continue_at.is_some() && w.cancelled_at.is_none() && w.sent_at.is_none()
                })
                .and_then(|w| {
                    Some(LimitContinueView {
                        continue_at: ts(w.continue_at?),
                        wait_id: w.id,
                    })
                }),
            state
                .store
                .live_handoff(session)
                .await
                .map_err(ApiError::internal)?
                .map(|h| h.id.to_string()),
        ),
        None => (None, None),
    };
    let pending_spec_change = crate::service::task_page::pending_spec_change(&*state.store, &task)
        .await
        .map_err(ApiError::internal)?
        .map(PendingSpecChangeView::from);
    // Every agent the page names (holder, event actors, senders), so it can say who.
    let mut ids: Vec<crate::domain::AgentId> = task.owner_agent_id.into_iter().collect();
    ids.extend(events.iter().filter_map(|e| e.actor.ids().0));
    ids.extend(thread.iter().filter_map(|m| m.from.ids().0));
    ids.sort_unstable();
    ids.dedup();
    let mut agents = Vec::with_capacity(ids.len());
    for a in ids {
        if let Some(agent) = state.store.get_agent(a).await.map_err(ApiError::internal)? {
            agents.push(AgentName {
                id: agent.id.to_string(),
                host: agent.host,
                harness: agent.harness,
            });
        }
    }
    let plan_specs = match &plan {
        Some(m) => {
            let submitted = state
                .store
                .latest_task_events(&[id], crate::domain::TaskEventKind::PlanSubmitted)
                .await
                .map_err(ApiError::internal)?;
            crate::service::specs::of_plan(submitted.first(), m.id)
        }
        None => Vec::new(),
    };
    Ok(Json(TaskDetail {
        task: TaskView::from(&task),
        plan_specs,
        agents,
        plan: plan.as_ref().map(MessageView::from),
        events: events
            .iter()
            .map(|e| EventView::new(e, devices.get(&e.id).cloned()))
            .collect(),
        thread: thread.iter().map(MessageView::from).collect(),
        projects: projects.iter().map(ToString::to_string).collect(),
        related: related
            .iter()
            .map(|r| RelatedView {
                task_id: r.other.id.to_string(),
                kind: r.link.kind.as_str().into(),
                outgoing: r.outgoing,
                label: r.label().into(),
                title: r.other.title.clone(),
                status: r.other.status.as_str().into(),
            })
            .collect(),
        prs: task_prs(&state, id).await?,
        limit_continue,
        handoff,
        pending_spec_change,
    }))
}

/// The task's PRs with each one's auto-merge pause (one batched read of the marks).
async fn task_prs(state: &AppState, id: TaskId) -> Result<Vec<TaskPrView>, ApiError> {
    use crate::store::PrKey;
    let prs = state
        .store
        .task_prs(&[id])
        .await
        .map_err(ApiError::internal)?;
    let host = crate::delivery::engine::github::github_host(&state.config.github.api_url);
    let key = |repo: &str, number: i64| PrKey {
        forge: "github".into(),
        host: host.clone(),
        repo_path: repo.to_string(),
        number,
    };
    let keys: Vec<PrKey> = prs
        .iter()
        .filter_map(|p| Some(key(&p.repo, p.number?)))
        .collect();
    let marks = state
        .store
        .engine_marks_of(&keys)
        .await
        .map_err(ApiError::internal)?;
    Ok(prs
        .iter()
        .map(|p| {
            let own: Vec<_> = marks
                .iter()
                .filter(|m| {
                    m.key.forge == "github"
                        && m.key.host == host
                        && Some(m.key.number) == p.number
                        && m.key.repo_path.eq_ignore_ascii_case(&p.repo)
                })
                .cloned()
                .collect();
            TaskPrView {
                repo: p.repo.clone(),
                number: p.number,
                url: p.url.clone(),
                state: word(&p.state),
                auto_merge_paused: crate::delivery::engine::decide::auto_merge::pause_marked(&own),
            }
        })
        .collect())
}

/// A task that exists, or a 404.
async fn existing(state: &AppState, id: TaskId) -> Result<crate::domain::Task, ApiError> {
    state
        .store
        .get_task(id)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| not_found("task"))
}

pub(super) async fn children(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Tasks> {
    let id: TaskId = parse(&id, "task")?;
    existing(&state, id).await?;
    let tasks = state
        .store
        .list_tasks(&TaskFilter {
            parent: Some(id),
            ..TaskFilter::default()
        })
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(Tasks {
        tasks: tasks.iter().map(TaskView::from).collect(),
        next: None,
    }))
}

pub(super) async fn events(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<EventsQuery>,
) -> ApiResult<Events> {
    let id: TaskId = parse(&id, "task")?;
    existing(&state, id).await?;
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let before = match q.before.as_deref().map(str::trim).filter(|b| !b.is_empty()) {
        Some(b) => Some(
            b.parse::<uuid::Uuid>()
                .map_err(|_| invalid(format!("unknown event {b:?}")))?,
        ),
        None => None,
    };
    let mut events = state
        .store
        .task_events_page(id, None, before, limit + 1)
        .await
        .map_err(ApiError::internal)?;
    let more = events.len() > limit as usize;
    events.truncate(limit as usize);
    let devices: std::collections::HashMap<_, _> = state
        .store
        .human_event_devices(id)
        .await
        .map_err(ApiError::internal)?
        .into_iter()
        .collect();
    Ok(Json(Events {
        next: more
            .then(|| events.last().map(|e| e.id.to_string()))
            .flatten(),
        events: events
            .iter()
            .map(|e| EventView::new(e, devices.get(&e.id).cloned()))
            .collect(),
    }))
}

pub(super) async fn checks(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Checks> {
    let id: TaskId = parse(&id, "task")?;
    let task = existing(&state, id).await?;
    let checks = crate::service::task_page::checks(&*state.store, task.id)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(match checks {
        None => Checks {
            state: "absent".into(),
            head: None,
            check: None,
        },
        Some(c) => Checks {
            state: c.state.into(),
            head: c.head,
            check: c.check.map(|k| CheckRun {
                head: k.head,
                base_ref: k.base_ref,
                at: ts(k.at),
                passed: k.passed,
                dirty: k.dirty,
                rules: k
                    .rules
                    .into_iter()
                    .map(|r| CheckRule {
                        id: r.id,
                        outcome: r.status,
                        reason: r.reason,
                    })
                    .collect(),
            }),
        },
    }))
}

pub(super) async fn needs(State(state): State<AppState>) -> ApiResult<Needs> {
    use crate::service::needs::{Hidden, Need};
    let all = crate::service::needs::load(&state.needs_ctx())
        .await
        .map_err(ApiError::internal)?;
    let mut needs = Vec::with_capacity(all.cards.len());
    for c in all.cards {
        let pending_spec_change = match (c.need, c.subject.or(c.about)) {
            (Need::ApproveSpecChange, Some(id)) => {
                match state.store.get_task(id).await.map_err(ApiError::internal)? {
                    Some(task) => {
                        crate::service::task_page::pending_spec_change(&*state.store, &task)
                            .await
                            .map_err(ApiError::internal)?
                    }
                    None => None,
                }
            }
            _ => None,
        };
        // A source card's `task_id` is the pending change it decides, not a task.
        let change_id = matches!(
            c.need,
            Need::SourceInstall | Need::PluginCommit | Need::SourceUpdate | Need::SourceAutoUpdated
        )
        .then(|| c.task_id.clone())
        .flatten();
        needs.push({
            let stale = c.question.as_ref().is_some_and(|q| q.stale);
            let question = c.question;
            NeedView {
                need: c.need.key().into(),
                label: c.need.label().into(),
                decision: c.class == crate::service::needs::Class::Decision,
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
                quick_replies: c.options,
                question_revision: question.as_ref().map(|q| q.revision),
                stale_at: question.and_then(|q| q.stale_at),
                stale,
                merge: c.merge.as_ref().map(MergeStatusView::from),
                pending_spec_change: pending_spec_change.map(PendingSpecChangeView::from),
                href: c.href,
                agent: c.agent,
                priority: c.priority.map(|p| p.as_str().to_string()),
                plan_body: c.plan_body,
                plan_only: c.plan_only,
                importance: c.importance.into(),
                reply_to: c.reply.as_ref().map(|r| format!("{}:{}", r.to_kind, r.to)),
                reply_subject: c.reply.map(|r| r.subject),
                reply_task_id: c.reply_task,
                pr_url: c.pr_url,
                stall: c.stall.map(|s| NeedStallView {
                    kind: s.kind.into(),
                    id: s.id,
                    can_redispatch: s.can_redispatch,
                }),
                stall_line: c.stall_line,
                lost_work: c.lost_work,
                change_id,
                autonomy_project: c.autonomy_project,
            }
        });
    }
    let hidden = |h: Hidden| HiddenNeedView {
        key: h.card.key,
        need: h.card.need.key().into(),
        label: h.card.need.label().into(),
        title: h.card.title,
        href: h.card.href,
        project_key: h.card.project.map(|p| p.key),
        until: h.until.map(|(_, iso)| iso),
    };
    Ok(Json(Needs {
        needs,
        snoozed: all.snoozed.into_iter().map(hidden).collect(),
        dismissed: all.dismissed.into_iter().map(hidden).collect(),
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

fn chat_err(e: crate::service::chat::ChatError) -> ApiError {
    use crate::service::chat::ChatError;
    match e {
        ChatError::NoAgent => not_found("agent"),
        ChatError::Message(e) => message_err(e),
        ChatError::Store(e) => ApiError::internal(e),
    }
}

pub(super) async fn chat_agents(State(state): State<AppState>) -> ApiResult<ChatAgents> {
    let list = state.chat().list().await.map_err(chat_err)?;
    Ok(Json(ChatAgents {
        agents: list.iter().map(ChatAgentRow::from).collect(),
    }))
}

pub(super) async fn chat_conversation(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<ConversationQuery>,
) -> ApiResult<ChatConversation> {
    let agent: AgentId = parse(&id, "agent")?;
    let page = match q.before.as_deref().filter(|b| !b.trim().is_empty()) {
        Some(b) => crate::service::chat::Page::Before(parse(b, "message")?),
        None => crate::service::chat::Page::Latest,
    };
    let chat = state.chat();
    let peer = chat
        .peer(agent)
        .await
        .map_err(chat_err)?
        .ok_or_else(|| not_found("agent"))?;
    let conv = chat.conversation(agent, page).await.map_err(chat_err)?;
    // The tasks the messages are about, in one read.
    let mut ids: Vec<TaskId> = conv.messages.iter().filter_map(|m| m.task).collect();
    ids.sort();
    ids.dedup();
    let titles: std::collections::HashMap<TaskId, String> = state
        .store
        .get_tasks(&ids)
        .await
        .map_err(ApiError::internal)?
        .into_iter()
        .map(|t| (t.id, t.title))
        .collect();
    let messages = conv
        .messages
        .iter()
        .map(|m| {
            let task = m.task.and_then(|t| {
                titles.get(&t).map(|title| ChatTaskRef {
                    id: t.to_string(),
                    short_id: crate::domain::short_id(t),
                    title: title.clone(),
                })
            });
            ChatEntry::new(m, task)
        })
        .collect();
    Ok(Json(ChatConversation {
        agent: ChatPeerView::from(&peer),
        messages,
        older: conv.older.map(|o| o.to_string()),
    }))
}

pub(super) async fn chat_read(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<ChatRead> {
    let agent: AgentId = parse(&id, "agent")?;
    let chat = state.chat();
    if chat.peer(agent).await.map_err(chat_err)?.is_none() {
        return Err(not_found("agent"));
    }
    let read = chat.mark_read(agent).await.map_err(chat_err)?;
    if read > 0 {
        // The classic top bar's counts too.
        state.ui.pulse.invalidate();
    }
    Ok(Json(ChatRead { read }))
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

pub(super) async fn usage_breakdown(
    State(state): State<AppState>,
    Query(q): Query<UsageBreakdownQuery>,
) -> ApiResult<UsageBreakdown> {
    let (group, name) = match q.group.as_deref().map(str::trim).unwrap_or("day") {
        "day" => (UsageGroup::Day, "day"),
        "project" => (UsageGroup::Project, "project"),
        "model" => (UsageGroup::Model, "model"),
        "harness" => (UsageGroup::Harness, "harness"),
        "host" => (UsageGroup::Host, "host"),
        other => return Err(invalid(format!("unknown group {other:?}"))),
    };
    let from =
        state.clock.now() - time::Duration::days(i64::from(q.days.unwrap_or(7).clamp(1, 366)));
    let filter = UsageFilter {
        from: Some(from),
        ..UsageFilter::default()
    };
    let mut rows = state
        .usage
        .summary(&filter, group)
        .await
        .map_err(ApiError::internal)?;
    if group == UsageGroup::Day {
        rows.sort_by(|a, b| a.key.cmp(&b.key));
    } else {
        rows.sort_by(|a, b| {
            b.cost_micros
                .total_cmp(&a.cost_micros)
                .then(a.key.cmp(&b.key))
        });
    }
    Ok(Json(UsageBreakdown {
        from: ts(from),
        group: name.to_string(),
        rows: rows.iter().map(UsageView::from).collect(),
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

pub(super) async fn dispatch_targets(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
) -> ApiResult<DispatchTargets> {
    let id: TaskId = parse(&raw_id, "task")?;
    let task = state
        .store
        .get_task(id)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| not_found("task"))?;
    dispatch_targets_for(&state, &task)
        .await
        .map(|targets| Json(targets.response))
}

pub(super) async fn dispatch_task(
    State(state): State<AppState>,
    Extension(op): Extension<Operator>,
    Path(raw_id): Path<String>,
    b: Result<Json<DispatchRequest>, JsonRejection>,
) -> ApiResult<DispatchAccepted> {
    let id: TaskId = parse(&raw_id, "task")?;
    let b = body(b)?;
    let request_id = b
        .request_id
        .parse::<uuid::Uuid>()
        .map_err(|_| invalid("request_id must be a UUID"))?;
    let payload = serde_json::to_string(&b.target).map_err(ApiError::internal)?;
    let target = b.target.clone();
    match dispatch_task_once(&state, &op, id, b, request_id, &payload).await {
        // An overlapping identical request may have finished the dispatch while this one
        // ran into the state it left behind: its completed ledger row is the acknowledgment.
        Err(error) if error.status == StatusCode::CONFLICT => {
            let completed = state
                .store
                .operator_task_dispatch(op.token, request_id)
                .await
                .map_err(ApiError::internal)?
                .is_some_and(|p| p.completed && p.task == id && p.payload == payload);
            if completed {
                Ok(Json(dispatch_accepted(request_id, target)))
            } else {
                Err(error)
            }
        }
        result => result,
    }
}

async fn dispatch_task_once(
    state: &AppState,
    op: &Operator,
    id: TaskId,
    b: DispatchRequest,
    request_id: uuid::Uuid,
    payload: &str,
) -> ApiResult<DispatchAccepted> {
    let mut retrying_pending = false;
    if let Some(previous) = state
        .store
        .operator_task_dispatch(op.token, request_id)
        .await
        .map_err(ApiError::internal)?
    {
        if previous.task != id || previous.payload != payload {
            return Err(conflict("request_id_reused"));
        }
        if previous.completed {
            return Ok(Json(dispatch_accepted(request_id, b.target)));
        }
        retrying_pending = true;
    }

    let task = state
        .store
        .get_task(id)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| not_found("task"))?;
    if !matches!(task.status, TaskStatus::Open | TaskStatus::Backlog) {
        let retry_was_claimed_by_target = match &b.target {
            DispatchTarget::Agent { agent } if retrying_pending => {
                let agent: AgentId = parse(agent, "agent")?;
                task.owner_agent_id == Some(agent)
            }
            _ => false,
        };
        if retry_was_claimed_by_target {
            return Ok(Json(dispatch_accepted(request_id, b.target)));
        }
        return Err(conflict("task_not_dispatchable"));
    }
    let targets = dispatch_targets_for(state, &task).await?;
    let selected_session = match &b.target {
        DispatchTarget::Agent { agent } => {
            let agent: AgentId = parse(agent, "agent")?;
            targets
                .agent_sessions
                .iter()
                .find(|(candidate, _)| *candidate == agent)
                .map(|(_, session)| *session)
                .map(Some)
                .ok_or_else(|| conflict("target_ineligible"))?
        }
        DispatchTarget::Fleet { harness, node } => {
            let found = targets.response.fleet.iter().any(|candidate| {
                candidate.harness == *harness && node.as_ref().is_none_or(|n| candidate.node == *n)
            });
            if !found {
                return Err(conflict("target_ineligible"));
            }
            None
        }
    };

    let request = crate::store::OperatorTaskDispatch {
        token: op.token,
        request_id,
        task: id,
        payload: payload.to_string(),
        completed: false,
        created_at: state.clock.now(),
    };
    if !state
        .store
        .insert_operator_task_dispatch(&request)
        .await
        .map_err(ApiError::internal)?
    {
        let previous = state
            .store
            .operator_task_dispatch(op.token, request_id)
            .await
            .map_err(ApiError::internal)?
            .ok_or_else(|| ApiError::internal("dispatch idempotency row disappeared"))?;
        if previous.task != id || previous.payload != payload {
            return Err(conflict("request_id_reused"));
        }
        if previous.completed {
            return Ok(Json(dispatch_accepted(request_id, b.target)));
        }
    }

    if task.status == TaskStatus::Backlog {
        let outcome = match &b.target {
            DispatchTarget::Agent { .. } => {
                let selected_session =
                    selected_session.ok_or_else(|| conflict("target_ineligible"))?;
                let now = state.clock.now();
                if let Err(error) = state
                    .tasks
                    .start_and_assign(
                        id,
                        &crate::store::BacklogDispatchAssignment::Session {
                            session: selected_session,
                            at: now,
                            live_since: now - state.config.presence_stale,
                            idle_before: now - crate::service::wake::IDLE_SETTLE,
                            token: op.token,
                            request_id,
                        },
                    )
                    .await
                {
                    if let TaskError::Store(StoreError::Conflict(reason)) = &error {
                        return Err(conflict(if reason.contains("target") {
                            "target_ineligible"
                        } else {
                            "task_not_dispatchable"
                        }));
                    }
                    return Err(task_err(error));
                }
                "wake_queued"
            }
            DispatchTarget::Fleet { harness, node } => {
                let placement = crate::service::fleet::Placement {
                    node: node.clone(),
                    labels: Vec::new(),
                    exact: true,
                };
                let result = crate::http::fleet::service(state)
                    .start_backlog_and_request_run(
                        id,
                        harness,
                        placement,
                        &op.token.to_string(),
                        op.token,
                        request_id,
                    )
                    .await;
                if let Err(error) = result {
                    return Err(ApiError::new(StatusCode::CONFLICT, error.to_string()));
                }
                "fleet_queued"
            }
        };
        return Ok(Json(DispatchAccepted {
            request_id: request_id.to_string(),
            target: b.target,
            outcome: outcome.into(),
        }));
    }
    let task = state
        .store
        .get_task(id)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| not_found("task"))?;
    let outcome = match &b.target {
        DispatchTarget::Agent { .. } => {
            let selected_session = selected_session.ok_or_else(|| conflict("target_ineligible"))?;
            let intent = crate::service::wake::decide::WakeIntent {
                target: crate::service::wake::decide::Target::Session(selected_session),
                task: Some(id),
                trigger: crate::domain::WakeTrigger::StartNow,
                priority: Some(task.priority),
                origin: crate::service::wake::decide::Origin::Human,
                expires_at: None,
                stable_id: Some(request_id.to_string()),
                text: None,
                idle_before: None,
            };
            let outcome = state
                .wake
                .submit_intent(
                    intent,
                    Some(&task),
                    None,
                    None,
                    &crate::service::wake::RouteOpts::default(),
                )
                .await
                .map_err(ApiError::internal)?;
            if matches!(outcome, crate::service::wake::SubmitOutcome::Dropped(_)) {
                return Err(conflict("target_ineligible"));
            }
            "wake_queued"
        }
        DispatchTarget::Fleet { harness, node } => {
            let placement = crate::service::fleet::Placement {
                node: node.clone(),
                labels: Vec::new(),
                exact: true,
            };
            let result = crate::http::fleet::service(state)
                .request_operator_run_placed(
                    id,
                    harness,
                    placement,
                    &op.token.to_string(),
                    op.token,
                    request_id,
                )
                .await;
            if let Err(e) = result {
                return Err(match e {
                    e @ (crate::service::fleet::FleetError::Store(_)
                    | crate::service::fleet::FleetError::Auth(_)) => ApiError::internal(e),
                    crate::service::fleet::FleetError::NoTask => not_found("task"),
                    other => ApiError::new(StatusCode::CONFLICT, other.to_string()),
                });
            }
            "fleet_queued"
        }
    };
    if matches!(&b.target, DispatchTarget::Agent { .. }) {
        state
            .store
            .complete_operator_task_dispatch(op.token, request_id)
            .await
            .map_err(ApiError::internal)?;
    }
    Ok(Json(DispatchAccepted {
        request_id: request_id.to_string(),
        target: b.target,
        outcome: outcome.into(),
    }))
}

fn dispatch_accepted(request_id: uuid::Uuid, target: DispatchTarget) -> DispatchAccepted {
    let outcome = match target {
        DispatchTarget::Agent { .. } => "wake_queued",
        DispatchTarget::Fleet { .. } => "fleet_queued",
    };
    DispatchAccepted {
        request_id: request_id.to_string(),
        target,
        outcome: outcome.into(),
    }
}

async fn dispatch_targets_for(
    state: &AppState,
    task: &crate::domain::Task,
) -> Result<DispatchTargetSet, ApiError> {
    let now = state.clock.now();
    let mut agents = Vec::new();
    let mut agent_sessions = Vec::new();
    for (agent, session) in state
        .wake
        .eligible_idle_agents(task)
        .await
        .map_err(ApiError::internal)?
    {
        agents.push(DispatchAgentTarget {
            agent: agent.id.to_string(),
            host: agent.host,
            harness: agent.harness,
        });
        agent_sessions.push((agent.id, session.id));
    }
    let mut fleet = Vec::new();
    if state
        .store
        .get_project(task.project_id)
        .await
        .map_err(ApiError::internal)?
        .is_some_and(|project| project.key.starts_with("github.com/"))
    {
        for node in state
            .store
            .fleet_nodes()
            .await
            .map_err(ApiError::internal)?
        {
            if node.status == crate::store::NodeStatus::Active
                && node.online(now)
                && task.eligibility.host.is_none()
            {
                for offer in &node.harnesses {
                    if offer.signed_in()
                        && task
                            .eligibility
                            .harness
                            .as_deref()
                            .is_none_or(|harness| harness == offer.name)
                    {
                        fleet.push(DispatchFleetTarget {
                            harness: offer.name.clone(),
                            node: node.name.clone(),
                        });
                    }
                }
            }
        }
    }
    Ok(DispatchTargetSet {
        response: DispatchTargets { agents, fleet },
        agent_sessions,
    })
}

struct DispatchTargetSet {
    response: DispatchTargets,
    agent_sessions: Vec<(AgentId, SessionId)>,
}

/// How long a forced wake's reservation may stand unsettled before a retry takes it over.
const WAKE_RESERVATION_TTL: time::Duration = time::Duration::minutes(2);

pub(super) async fn force_wake(
    State(state): State<AppState>,
    Extension(op): Extension<Operator>,
    Path(raw_id): Path<String>,
    b: Result<Json<ForceWakeRequest>, JsonRejection>,
) -> ApiResult<ForceWakeAccepted> {
    use crate::service::wake::force::ForceTarget;
    let id: TaskId = parse(&raw_id, "task")?;
    let b = body(b)?;
    let request_id = b
        .request_id
        .parse::<uuid::Uuid>()
        .map_err(|_| invalid("request_id must be a UUID"))?;
    let target = match (b.target.as_deref(), b.agent.as_deref()) {
        (None, None) => ForceTarget::Default,
        (Some("holder"), None) => ForceTarget::Holder,
        (None, Some(agent)) => ForceTarget::Agent(parse(agent, "agent")?),
        _ => return Err(invalid("target is \"holder\", or name an agent; not both")),
    };
    let asked = serde_json::json!({ "target": b.target, "agent": b.agent });
    // Whether this request holds the id's reservation: taken over from an abandoned one.
    let mut held = false;
    if let Some(p) = state
        .store
        .operator_task_dispatch(op.token, request_id)
        .await
        .map_err(ApiError::internal)?
    {
        match recorded_wake(&state, &op, &p, id, &asked).await? {
            Some(answer) => return Ok(Json(answer)),
            None => held = true,
        }
    }
    let task = state
        .store
        .get_task(id)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| not_found("task"))?;
    // Reserved before the wake: of two requests with one id, exactly one goes on.
    let reserved = crate::store::OperatorTaskDispatch {
        token: op.token,
        request_id,
        task: id,
        payload: serde_json::json!({ "wake": asked }).to_string(),
        completed: false,
        created_at: state.clock.now(),
    };
    if !held
        && !state
            .store
            .insert_operator_task_dispatch(&reserved)
            .await
            .map_err(ApiError::internal)?
    {
        let p = state
            .store
            .operator_task_dispatch(op.token, request_id)
            .await
            .map_err(ApiError::internal)?
            .ok_or_else(|| ApiError::internal("wake idempotency row disappeared"))?;
        if let Some(answer) = recorded_wake(&state, &op, &p, id, &asked).await? {
            return Ok(Json(answer));
        }
    }
    let woken = match state
        .wake
        .force_wake(&task, target, Some(&request_id.to_string()))
        .await
    {
        Ok(woken) => woken,
        Err(e) => {
            // Refused: nothing was sent, so the id may be used again.
            state
                .store
                .settle_operator_task_dispatch(op.token, request_id, None)
                .await
                .map_err(ApiError::internal)?;
            return Err(force_wake_err(e));
        }
    };
    let answer = ForceWakeAccepted {
        request_id: request_id.to_string(),
        agent: woken.choice.agent.id.to_string(),
        holder: woken.choice.holder,
        chosen_by: woken.choice.chosen_by.as_str().into(),
        outcome: woken.outcome.as_str().into(),
        note: woken
            .choice
            .holder_offline
            .then(|| "the holder is offline".into()),
    };
    settle_wake(&state, &op, request_id, &asked, &answer).await?;
    Ok(Json(answer))
}

fn force_wake_err(e: crate::service::wake::force::ForceWakeError) -> ApiError {
    use crate::service::wake::force::ForceWakeError as E;
    match e {
        E::Store(e) => ApiError::internal(e),
        E::NoTarget(why) => conflict(&format!("no_target_available: {why}")),
        e => conflict(e.code()),
    }
}

async fn settle_wake(
    state: &AppState,
    op: &Operator,
    request_id: uuid::Uuid,
    asked: &serde_json::Value,
    answer: &ForceWakeAccepted,
) -> Result<(), ApiError> {
    let payload = serde_json::json!({ "wake": asked, "answer": answer }).to_string();
    state
        .store
        .settle_operator_task_dispatch(op.token, request_id, Some(&payload))
        .await
        .map_err(ApiError::internal)
}

/// What a forced-wake request meeting the ledger row `p` of its id answers: another task or
/// body, `request_id_reused`; completed, its stored answer; reserved under
/// `WAKE_RESERVATION_TTL`, `wake_in_progress`. An older reservation was abandoned: if its
/// wake went out (a `wake_forced` event carrying this request id), the row is settled with
/// it and nothing is sent again; else `Ok(None)`, this request took it over and goes on.
async fn recorded_wake(
    state: &AppState,
    op: &Operator,
    p: &crate::store::OperatorTaskDispatch,
    id: TaskId,
    asked: &serde_json::Value,
) -> Result<Option<ForceWakeAccepted>, ApiError> {
    let stored: serde_json::Value =
        serde_json::from_str(&p.payload).unwrap_or(serde_json::Value::Null);
    if p.task != id || stored.get("wake") != Some(asked) {
        return Err(conflict("request_id_reused"));
    }
    if p.completed {
        return serde_json::from_value(stored["answer"].clone())
            .map(Some)
            .map_err(ApiError::internal);
    }
    let now = state.clock.now();
    if p.created_at + WAKE_RESERVATION_TTL >= now {
        return Err(conflict("wake_in_progress"));
    }
    // Its own wake, if it went out: the `wake_forced` event naming this request id.
    let request = p.request_id.to_string();
    let own = state
        .store
        .task_events_of_kind(&[id], crate::domain::TaskEventKind::WakeForced)
        .await
        .map_err(ApiError::internal)?
        .into_iter()
        .filter_map(|e| e.payload)
        .find(|p| p["request_id"].as_str() == Some(request.as_str()));
    if let Some(payload) = own {
        let words = |k: &str| payload[k].as_str().unwrap_or_default().to_string();
        let answer = ForceWakeAccepted {
            request_id: request,
            agent: words("agent_id"),
            holder: payload["holder"].as_bool().unwrap_or(false),
            chosen_by: words("chosen_by"),
            outcome: words("outcome"),
            note: None,
        };
        settle_wake(state, op, p.request_id, asked, &answer).await?;
        return Ok(Some(answer));
    }
    if state
        .store
        .take_over_operator_task_dispatch(op.token, p.request_id, p.created_at, now)
        .await
        .map_err(ApiError::internal)?
    {
        return Ok(None);
    }
    Err(conflict("wake_in_progress"))
}

pub(super) async fn plan_this(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<TaskView> {
    let id: TaskId = parse(&id, "task")?;
    let task = state.tasks.plan_this(id).await.map_err(task_err)?;
    Ok(Json(TaskView::from(&task)))
}

/// `GET /v1/operator/backlog?project=`: the classic Backlog page's read, every row.
pub(super) async fn backlog(
    State(state): State<AppState>,
    Query(q): Query<BacklogQuery>,
) -> ApiResult<Backlog> {
    let project = match q.project.as_deref().filter(|p| !p.trim().is_empty()) {
        Some(p) => Some(project(&state, p).await?.id),
        None => None,
    };
    let sections = crate::service::backlog::sections(&*state.store, project, true, false)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(Backlog {
        sections: sections
            .into_iter()
            .map(|s| BacklogSection {
                project_id: s.project.to_string(),
                active: s.active.into_iter().map(BacklogRow::from).collect(),
                rows: s.rows.into_iter().map(BacklogRow::from).collect(),
            })
            .collect(),
    }))
}

/// `POST /v1/operator/tasks/{id}/rank`: a backlog task among its siblings in its section,
/// as the Backlog page's Move up and Move down, or its rank cleared. An open task ranks on
/// the Queue (`POST /v1/operator/queue/rank`).
pub(super) async fn set_rank(
    State(state): State<AppState>,
    Path(id): Path<String>,
    b: Result<Json<SetRank>, JsonRejection>,
) -> ApiResult<TaskView> {
    use crate::service::rank::{self, RankError};
    let id: TaskId = parse(&id, "task")?;
    let b = body(b)?;
    let opt = |v: Option<&str>| -> Result<Option<TaskId>, ApiError> {
        match v.map(str::trim).filter(|v| !v.is_empty()) {
            Some(v) => Ok(Some(parse(v, "task")?)),
            None => Ok(None),
        }
    };
    let (after, before) = (opt(b.after.as_deref())?, opt(b.before.as_deref())?);
    let task = state
        .store
        .get_task(id)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| not_found("task"))?;
    if task.status != TaskStatus::Backlog {
        return Err(conflict("not_in_backlog"));
    }
    let result = if b.clear {
        rank::clear(&*state.store, id).await
    } else {
        let filter = match b.project.as_deref().filter(|p| !p.trim().is_empty()) {
            Some(p) => Some(project(&state, p).await?.id),
            None => None,
        };
        let (_, scope) = crate::service::backlog::rank_scope(&*state.store, &task, filter)
            .await
            .map_err(ApiError::internal)?;
        rank::move_in_backlog(&*state.store, id, after, before, scope).await
    };
    let task = match result {
        Ok(task) => task,
        Err(RankError::NotFound) => return Err(not_found("task")),
        Err(RankError::Stale) => return Err(conflict("rank_changed")),
        Err(RankError::Store(e)) => return Err(ApiError::internal(e)),
        Err(e) => return Err(ApiError::new(StatusCode::CONFLICT, e.to_string())),
    };
    state
        .bus
        .emit(crate::events::Event::QueueRanked { ranked: id })
        .await;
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

/// A delivery action's refusal: the task's by its code, the rest as a conflict in words.
fn delivery_err(e: crate::service::delivery::DeliveryError) -> ApiError {
    use crate::service::delivery::DeliveryError;
    match e {
        DeliveryError::Task(e) => task_err(e),
        DeliveryError::Store(e) => ApiError::internal(e),
        e @ DeliveryError::BadPrUrl(_) => invalid(e.to_string()),
        e => conflict(&e.to_string()),
    }
}

/// Marks a task done as it is (Complete anyway); a task already done is left as it is. A
/// delivering task skips its remaining stages, its `note` posted into its thread first.
pub(super) async fn mark_done(
    State(state): State<AppState>,
    Path(id): Path<String>,
    b: Result<Json<MarkDone>, JsonRejection>,
) -> ApiResult<TaskView> {
    let id: TaskId = parse(&id, "task")?;
    let note = body(b)?.note.filter(|n| !n.trim().is_empty());
    let task = state
        .store
        .get_task(id)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| not_found("task"))?;
    if task.status == TaskStatus::Done {
        return Ok(Json(TaskView::from(&task)));
    }
    if crate::service::tasks::HUMAN_DONE_FROM.contains(&task.status) {
        state
            .tasks
            .mark_done_by_human(id, note, crate::service::tasks::DoneScope::Only)
            .await
            .map_err(task_err)?;
    } else {
        if task.status == TaskStatus::Delivering {
            state
                .messages
                .post_human_note(id, note.as_deref().unwrap_or_default())
                .await
                .map_err(message_err)?;
        }
        state.delivery.mark_done(id).await.map_err(delivery_err)?;
    }
    task_view(&state, id).await
}

/// Moves a task back to open (Back to open, a force release); an open task is left as it is.
pub(super) async fn reopen(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<TaskView> {
    let id: TaskId = parse(&id, "task")?;
    let task = state
        .store
        .get_task(id)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| not_found("task"))?;
    if task.status == TaskStatus::Open {
        return Ok(Json(TaskView::from(&task)));
    }
    let task = state.tasks.force_release(id).await.map_err(task_err)?;
    Ok(Json(TaskView::from(&task)))
}

// ---------------------------------------------------------------- the task page's panels

pub(super) async fn link_pr(
    State(state): State<AppState>,
    Path(id): Path<String>,
    b: Result<Json<LinkPr>, JsonRejection>,
) -> ApiResult<TaskView> {
    let id: TaskId = parse(&id, "task")?;
    let url = body(b)?.url;
    let task = state
        .delivery
        .link_pr(Caller::Human, id, &url)
        .await
        .map_err(delivery_err)?;
    Ok(Json(TaskView::from(&task)))
}

pub(super) async fn unlink_pr(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<TaskView> {
    let id: TaskId = parse(&id, "task")?;
    let task = state
        .delivery
        .unlink_pr(id, None, crate::domain::Actor::Human, None)
        .await
        .map_err(delivery_err)?;
    Ok(Json(TaskView::from(&task)))
}

pub(super) async fn advance(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<TaskView> {
    let id: TaskId = parse(&id, "task")?;
    let task = state.delivery.advance(id).await.map_err(delivery_err)?;
    Ok(Json(TaskView::from(&task)))
}

pub(super) async fn recheck(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Done> {
    let id: TaskId = parse(&id, "task")?;
    existing(&state, id).await?;
    state.task_page().recheck(id).await?;
    Ok(Json(Done { ok: true }))
}

pub(super) async fn estimate(
    State(state): State<AppState>,
    Path(id): Path<String>,
    b: Result<Json<Estimate>, JsonRejection>,
) -> ApiResult<TaskView> {
    let id: TaskId = parse(&id, "task")?;
    let b = body(b)?;
    state
        .task_page()
        .revise_estimate(id, &b.size, &b.rationale, &b.requirements)
        .await?;
    task_view(&state, id).await
}

pub(super) async fn add_project(
    State(state): State<AppState>,
    Path(id): Path<String>,
    b: Result<Json<AddProject>, JsonRejection>,
) -> ApiResult<TaskView> {
    let id: TaskId = parse(&id, "task")?;
    let p = project(&state, &body(b)?.project).await?;
    let task = state
        .tasks
        .add_projects(Caller::Human, id, &[p.id])
        .await
        .map_err(task_err)?;
    Ok(Json(TaskView::from(&task)))
}

pub(super) async fn add_related(
    State(state): State<AppState>,
    Path(id): Path<String>,
    b: Result<Json<AddRelated>, JsonRejection>,
) -> ApiResult<TaskView> {
    let id: TaskId = parse(&id, "task")?;
    let b = body(b)?;
    state
        .task_page()
        .add_related(id, &b.task, &b.kind, b.until.as_deref().unwrap_or_default())
        .await?;
    task_view(&state, id).await
}

pub(super) async fn remove_related(
    State(state): State<AppState>,
    Path((id, other)): Path<(String, String)>,
) -> ApiResult<TaskView> {
    let id: TaskId = parse(&id, "task")?;
    let other: TaskId = parse(&other, "task")?;
    let task = state
        .tasks
        .relate(Caller::Human, id, &[], &[other])
        .await
        .map_err(task_err)?;
    Ok(Json(TaskView::from(&task)))
}

pub(super) async fn set_parent(
    State(state): State<AppState>,
    Path(id): Path<String>,
    b: Result<Json<SetParent>, JsonRejection>,
) -> ApiResult<TaskView> {
    let id: TaskId = parse(&id, "task")?;
    let parent = crate::service::task_page::pasted_task(&body(b)?.parent)?;
    let task = state
        .tasks
        .move_under(Caller::Human, id, parent)
        .await
        .map_err(task_err)?;
    Ok(Json(TaskView::from(&task)))
}

async fn decide_spec_change(
    state: AppState,
    id: String,
    b: Result<Json<SpecChangeDecision>, JsonRejection>,
    approve: bool,
) -> ApiResult<TaskView> {
    let id: TaskId = parse(&id, "task")?;
    let b = body(b)?;
    let proposal: uuid::Uuid = b
        .proposal
        .trim()
        .parse()
        .map_err(|_| conflict("spec_change_changed"))?;
    let task = state
        .tasks
        .decide_spec_change(id, proposal, approve, b.note.as_deref())
        .await
        .map_err(task_err)?;
    Ok(Json(TaskView::from(&task)))
}

pub(super) async fn approve_spec_change(
    State(state): State<AppState>,
    Path(id): Path<String>,
    b: Result<Json<SpecChangeDecision>, JsonRejection>,
) -> ApiResult<TaskView> {
    decide_spec_change(state, id, b, true).await
}

pub(super) async fn reject_spec_change(
    State(state): State<AppState>,
    Path(id): Path<String>,
    b: Result<Json<SpecChangeDecision>, JsonRejection>,
) -> ApiResult<TaskView> {
    decide_spec_change(state, id, b, false).await
}

pub(super) async fn stop_plan_auto(
    State(state): State<AppState>,
    Path(id): Path<String>,
    b: Result<Json<PlanStop>, JsonRejection>,
) -> ApiResult<PlanStopped> {
    use crate::service::tasks::PlanAutoStop;
    let id: TaskId = parse(&id, "task")?;
    let plan: MessageId = body(b)?
        .plan
        .trim()
        .parse()
        .map_err(|_| conflict("plan_changed"))?;
    let outcome = match state
        .tasks
        .stop_plan_auto(id, plan)
        .await
        .map_err(task_err)?
    {
        PlanAutoStop::Stopped => "stopped",
        PlanAutoStop::AlreadyApproved => "already_approved",
        PlanAutoStop::NothingPending => "nothing_pending",
    };
    Ok(Json(PlanStopped {
        outcome: outcome.into(),
    }))
}

pub(super) async fn cancel_limit_continue(
    State(state): State<AppState>,
    Path(id): Path<String>,
    b: Result<Json<LimitContinueCancel>, JsonRejection>,
) -> ApiResult<Done> {
    let id: TaskId = parse(&id, "task")?;
    let wait = body(b)?.wait_id;
    state.task_page().cancel_limit_continue(id, &wait).await?;
    Ok(Json(Done { ok: true }))
}

pub(super) async fn auto_merge_pause(
    State(state): State<AppState>,
    Path(id): Path<String>,
    b: Result<Json<AutoMergePause>, JsonRejection>,
) -> ApiResult<Done> {
    let id: TaskId = parse(&id, "task")?;
    let b = body(b)?;
    state
        .task_page()
        .set_auto_merge_paused(id, b.pr, b.repo.as_deref().unwrap_or_default(), b.paused)
        .await?;
    Ok(Json(Done { ok: true }))
}

pub(super) async fn auto_merge_approval(
    State(state): State<AppState>,
    Path(id): Path<String>,
    b: Result<Json<AutoMergeApproval>, JsonRejection>,
) -> ApiResult<Done> {
    let id: TaskId = parse(&id, "task")?;
    let b = body(b)?;
    state
        .task_page()
        .set_merge_approval(id, b.pr, b.repo.as_deref().unwrap_or_default(), b.approved)
        .await?;
    Ok(Json(Done { ok: true }))
}

/// The session holding the task, or a 409.
fn owner_session(task: &crate::domain::Task) -> Result<SessionId, ApiError> {
    task.owner_session_id
        .ok_or_else(|| conflict("This task has no owning session."))
}

pub(super) async fn hand_off(
    State(state): State<AppState>,
    Path(id): Path<String>,
    b: Result<Json<HandOff>, JsonRejection>,
) -> ApiResult<Done> {
    let id: TaskId = parse(&id, "task")?;
    let read = body(b)?.session;
    let session = owner_session(&existing(&state, id).await?)?;
    if read.is_some_and(|r| r.trim() != session.to_string()) {
        return Err(conflict("owner_changed"));
    }
    state
        .handoff
        .request(
            session,
            crate::domain::HandoffTrigger::Human,
            crate::domain::HandoffBy::Human,
            None,
        )
        .await
        .map_err(ApiError::internal)?
        .map_err(|e| conflict(&e.message()))?;
    Ok(Json(Done { ok: true }))
}

pub(super) async fn cancel_handoff(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Done> {
    let id: TaskId = parse(&id, "task")?;
    let session = owner_session(&existing(&state, id).await?)?;
    let ended = || conflict("That handoff has already ended.");
    let live = state
        .store
        .live_handoff(session)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(ended)?;
    state
        .handoff
        .cancel(live.id, "Cancelled by the owner")
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(ended)?;
    Ok(Json(Done { ok: true }))
}

// ---------------------------------------------------------------- messages and needs

pub(super) async fn send_message(
    State(state): State<AppState>,
    b: Result<Json<SendMessage>, JsonRejection>,
) -> ApiResult<MessageView> {
    let b = body(b)?;
    required(&b.body)?;
    let (kind, id) = b.to.split_once(':').unwrap_or(("", ""));
    let to = crate::service::messages::address(kind, id)?;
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
    use crate::service::needs::HideError;
    crate::service::needs::hide_card(&state.needs_ctx(), &b.key, &b.fingerprint, &b.hide_for)
        .await
        .map_err(|e| match e {
            HideError::Conflict(_) => conflict("card_changed"),
            HideError::Invalid(m) => invalid(m),
            HideError::Store(e) => ApiError::internal(e),
        })?;
    // A hide publishes no event: the shared counts are stale and the open tabs get new ones.
    state.ui.pulse.invalidate();
    Ok(Json(Done { ok: true }))
}

pub(super) async fn needs_unhide(
    State(state): State<AppState>,
    b: Result<Json<NeedsUnhide>, JsonRejection>,
) -> ApiResult<Done> {
    crate::service::needs::unhide_card(&state.needs_ctx(), &body(b)?.key)
        .await
        .map_err(ApiError::internal)?;
    state.ui.pulse.invalidate();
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

/// `POST /v1/operator/projects/{id}/reprioritize`, idempotent on `request_id` through the
/// operator request ledger (the dispatch's): files the project's reprioritize task, or
/// returns the live one; a retry answers the same task. A request still under way is a 409
/// `reprioritize_in_progress`, one with too few tasks to order a 409 `too_few_tasks`.
pub(super) async fn reprioritize(
    State(state): State<AppState>,
    Extension(op): Extension<Operator>,
    Path(id): Path<String>,
    b: Result<Json<Reprioritize>, JsonRejection>,
) -> ApiResult<TaskView> {
    let p = project(&state, &id).await?;
    let b = body(b)?;
    let request_id = b
        .request_id
        .parse::<uuid::Uuid>()
        .map_err(|_| invalid("request_id must be a UUID"))?;
    let asked = serde_json::json!(p.id);
    let answer = async |task: TaskId| -> ApiResult<TaskView> {
        let t = state
            .store
            .get_task(task)
            .await
            .map_err(ApiError::internal)?
            .ok_or_else(|| not_found("task"))?;
        Ok(Json(TaskView::from(&t)))
    };
    // The ledger's task column names a task that exists only once it is filed: the
    // reservation holds the project's id there, and the filed task is in the payload.
    let reserved = crate::store::OperatorTaskDispatch {
        token: op.token,
        request_id,
        task: TaskId::from(p.id.as_uuid()),
        payload: serde_json::json!({ "reprioritize": asked }).to_string(),
        completed: false,
        created_at: state.clock.now(),
    };
    let mut row = state
        .store
        .operator_task_dispatch(op.token, request_id)
        .await
        .map_err(ApiError::internal)?;
    if row.is_none()
        && !state
            .store
            .insert_operator_task_dispatch(&reserved)
            .await
            .map_err(ApiError::internal)?
    {
        row = state
            .store
            .operator_task_dispatch(op.token, request_id)
            .await
            .map_err(ApiError::internal)?;
    }
    if let Some(r) = row {
        let stored: serde_json::Value =
            serde_json::from_str(&r.payload).unwrap_or(serde_json::Value::Null);
        if stored.get("reprioritize") != Some(&asked) {
            return Err(conflict("request_id_reused"));
        }
        if r.completed {
            if stored["too_few"] == true {
                return Err(conflict("too_few_tasks"));
            }
            let task = stored["task"]
                .as_str()
                .and_then(|t| t.parse().ok())
                .ok_or_else(|| ApiError::internal("reprioritize ledger row without a task"))?;
            return answer(task).await;
        }
        // Abandoned (the server stopped mid-request): taken over only while it is still
        // the reservation read, so of two retries one goes on.
        let now = state.clock.now();
        if !(r.created_at + MERGE_RESERVATION_TTL < now
            && state
                .store
                .take_over_operator_task_dispatch(op.token, request_id, r.created_at, now)
                .await
                .map_err(ApiError::internal)?)
        {
            return Err(conflict("reprioritize_in_progress"));
        }
    }
    let done = match state.tasks.reprioritize(p.id).await {
        Ok(done) => done,
        Err(e) => {
            state
                .store
                .settle_operator_task_dispatch(op.token, request_id, None)
                .await
                .map_err(ApiError::internal)?;
            return Err(task_err(e));
        }
    };
    let Some(task) = done.task() else {
        // Settled, so a retry of this id answers the same, even once the project has more.
        let payload = serde_json::json!({ "reprioritize": asked, "too_few": true }).to_string();
        state
            .store
            .settle_operator_task_dispatch(op.token, request_id, Some(&payload))
            .await
            .map_err(ApiError::internal)?;
        return Err(conflict("too_few_tasks"));
    };
    let payload = serde_json::json!({ "reprioritize": asked, "task": task.id }).to_string();
    state
        .store
        .settle_operator_task_dispatch(op.token, request_id, Some(&payload))
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(TaskView::from(task)))
}

/// Turns the project's Released stage off (the No releases card); already off, nothing
/// changes.
pub(super) async fn released_off(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Done> {
    let p = project(&state, &id).await?;
    state
        .delivery
        .released_off(&p)
        .await
        .map_err(delivery_err)?;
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

// ---------------------------------------------------------------- merge from the app

fn merge_err(e: crate::service::delivery::owner_merge::OwnerMergeError) -> ApiError {
    use crate::service::delivery::owner_merge::OwnerMergeError as E;
    match e {
        E::Unavailable(reason) => {
            ApiError::new(StatusCode::CONFLICT, "merge_unavailable").with_detail(reason)
        }
        E::InProgress => conflict("merge_in_progress"),
        E::CardChanged => conflict("card_changed"),
        E::NotReady(_) | E::NoStack => conflict("not_ready"),
        E::ApprovalRequired => conflict("approval_required"),
        E::Delivery(crate::service::delivery::DeliveryError::NotNow(_)) => conflict("not_ready"),
        E::Delivery(e) => ApiError::internal(e),
    }
}

/// The part of a merge request a retry must send again.
fn merge_request_json(b: &MergeRequest) -> serde_json::Value {
    serde_json::json!({ "fingerprint": b.fingerprint, "approve_high_risk": b.approve_high_risk })
}

pub(super) async fn merge_status(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
) -> ApiResult<MergeStatusView> {
    let id: TaskId = parse(&raw_id, "task")?;
    let status = state
        .delivery
        .merge_status(state.merger.as_deref(), id)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| not_found("task"))?;
    Ok(Json(MergeStatusView::from(&status)))
}

/// `POST /v1/operator/tasks/{id}/merge`, idempotent on `request_id` through the operator
/// request ledger (the dispatch's): the first call writes the run's marks, a retry answers
/// the same acknowledgment.
pub(super) async fn merge(
    State(state): State<AppState>,
    Extension(op): Extension<Operator>,
    Path(raw_id): Path<String>,
    b: Result<Json<MergeRequest>, JsonRejection>,
) -> ApiResult<MergeAccepted> {
    let id: TaskId = parse(&raw_id, "task")?;
    let b = body(b)?;
    let request_id = b
        .request_id
        .parse::<uuid::Uuid>()
        .map_err(|_| invalid("request_id must be a UUID"))?;
    let asked = merge_request_json(&b);
    let accepted = |prs: Vec<i64>| {
        Json(MergeAccepted {
            request_id: request_id.to_string(),
            task_id: id.to_string(),
            prs,
        })
    };
    // Whether this request holds the id's reservation: taken over from an abandoned one.
    let mut held = false;
    if let Some(p) = state
        .store
        .operator_task_dispatch(op.token, request_id)
        .await
        .map_err(ApiError::internal)?
    {
        match recorded_merge(&state, &op, &p, id, &asked).await? {
            Some(prs) => return Ok(accepted(prs)),
            None => held = true,
        }
    }
    if state
        .store
        .get_task(id)
        .await
        .map_err(ApiError::internal)?
        .is_none()
    {
        return Err(not_found("task"));
    }
    // The id is reserved before any mark is written: of two requests with one id, the
    // ledger's unique insert lets exactly one go on.
    let reserved = crate::store::OperatorTaskDispatch {
        token: op.token,
        request_id,
        task: id,
        payload: serde_json::json!({ "merge": asked }).to_string(),
        completed: false,
        created_at: state.clock.now(),
    };
    if !held
        && !state
            .store
            .insert_operator_task_dispatch(&reserved)
            .await
            .map_err(ApiError::internal)?
    {
        let p = state
            .store
            .operator_task_dispatch(op.token, request_id)
            .await
            .map_err(ApiError::internal)?
            .ok_or_else(|| ApiError::internal("merge idempotency row disappeared"))?;
        if let Some(prs) = recorded_merge(&state, &op, &p, id, &asked).await? {
            return Ok(accepted(prs));
        }
        // Taken over from an abandoned holder: this request goes on with it.
    }
    let status = match state
        .delivery
        .start_owner_merge(
            state.merger.as_deref(),
            id,
            &b.fingerprint,
            b.approve_high_risk,
            &request_id.to_string(),
            Some(op.token),
        )
        .await
    {
        Ok(status) => status,
        Err(e) => {
            // Refused: nothing was written, so the id may be used again.
            state
                .store
                .settle_operator_task_dispatch(op.token, request_id, None)
                .await
                .map_err(ApiError::internal)?;
            return Err(merge_err(e));
        }
    };
    let prs = status.run_numbers();
    settle_merge(&state, &op, request_id, &asked, &prs).await?;
    Ok(accepted(prs))
}

/// Completes the reserved merge request with the PRs it accepted: what a retry answers.
async fn settle_merge(
    state: &AppState,
    op: &Operator,
    request_id: uuid::Uuid,
    asked: &serde_json::Value,
    prs: &[i64],
) -> Result<(), ApiError> {
    let payload = serde_json::json!({ "merge": asked, "prs": prs }).to_string();
    state
        .store
        .settle_operator_task_dispatch(op.token, request_id, Some(&payload))
        .await
        .map_err(ApiError::internal)
}

/// How long a reservation may stand with no mark written before a retry takes it over: a
/// request runs in seconds, so one older than this was abandoned (the server stopped).
const MERGE_RESERVATION_TTL: time::Duration = time::Duration::minutes(2);

/// What a request meeting the ledger row `p` of its id answers. Another task or body:
/// `request_id_reused`. Completed: the PRs it accepted. Still reserved: `merge_in_progress`,
/// unless its marks are in (the stack's bottom PR, written last, carries its id), when the
/// row is completed now. None of these writes a mark. `Ok(None)`: this request took over an
/// abandoned reservation (older than `MERGE_RESERVATION_TTL`, no mark) and goes on with it.
async fn recorded_merge(
    state: &AppState,
    op: &Operator,
    p: &crate::store::OperatorTaskDispatch,
    id: TaskId,
    asked: &serde_json::Value,
) -> Result<Option<Vec<i64>>, ApiError> {
    let stored: serde_json::Value =
        serde_json::from_str(&p.payload).unwrap_or(serde_json::Value::Null);
    if p.task != id || stored.get("merge") != Some(asked) {
        return Err(conflict("request_id_reused"));
    }
    if p.completed {
        return Ok(Some(
            stored["prs"]
                .as_array()
                .map(|a| a.iter().filter_map(|n| n.as_i64()).collect())
                .unwrap_or_default(),
        ));
    }
    let intent = p.request_id.to_string();
    let Some(current) = state
        .delivery
        .merge_status(state.merger.as_deref(), id)
        .await
        .map_err(ApiError::internal)?
        .filter(|s| s.intent.as_deref() == Some(intent.as_str()))
    else {
        // Abandoned: taken over only while it is still the reservation read, so of two
        // retries racing for it one goes on and the other waits.
        let now = state.clock.now();
        if p.created_at + MERGE_RESERVATION_TTL < now
            && state
                .store
                .take_over_operator_task_dispatch(op.token, p.request_id, p.created_at, now)
                .await
                .map_err(ApiError::internal)?
        {
            return Ok(None);
        }
        return Err(conflict("merge_in_progress"));
    };
    let prs = current.run_numbers();
    settle_merge(state, op, p.request_id, asked, &prs).await?;
    Ok(Some(prs))
}

pub(super) async fn merge_approve(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    b: Result<Json<MergeApprove>, JsonRejection>,
) -> ApiResult<MergeApproved> {
    let id: TaskId = parse(&raw_id, "task")?;
    let b = body(b)?;
    let prs = state
        .delivery
        .approve_owner_merge(state.merger.as_deref(), id, &b.fingerprint)
        .await
        .map_err(merge_err)?;
    Ok(Json(MergeApproved { prs }))
}

pub(super) async fn merge_cancel(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
) -> ApiResult<Done> {
    let id: TaskId = parse(&raw_id, "task")?;
    state
        .delivery
        .cancel_owner_merge(state.merger.as_deref(), id)
        .await
        .map_err(|e| match e {
            crate::service::delivery::owner_merge::OwnerMergeError::NoStack => not_found("task"),
            e => merge_err(e),
        })?;
    Ok(Json(Done { ok: true }))
}

/// The bulk action and its ids, or a 422.
fn bulk_input<S: AsRef<str>>(
    action: &str,
    ids: impl IntoIterator<Item = S>,
) -> Result<(BulkAction, Vec<TaskId>), ApiError> {
    let action =
        BulkAction::parse(action.trim()).ok_or_else(|| invalid("action must be start or plan"))?;
    let ids = bulk_ids(ids).map_err(|e| invalid(e.to_string()))?;
    Ok((action, ids))
}

/// `GET /v1/operator/backlog/bulk?action=&ids=a,b`: a read; nothing is reserved or changed.
pub(super) async fn bulk_preview(
    State(state): State<AppState>,
    Query(q): Query<BulkQuery>,
) -> ApiResult<BulkPreview> {
    let (action, ids) = bulk_input(&q.action, q.ids.split(','))?;
    let items = state
        .tasks
        .bulk_preview(action, &ids)
        .await
        .map_err(task_err)?;
    let start = action == BulkAction::Start;
    let tasks: Vec<BulkPreviewTask> = items
        .into_iter()
        .map(|i| {
            let eligible = i.skip.is_none();
            let fact = |v| (start && eligible).then_some(v);
            BulkPreviewTask {
                id: i.id.to_string(),
                title: i.task.map(|t| t.title),
                eligible,
                reason: i.skip.map(|r| r.as_str().to_string()),
                starts: fact(i.starts),
                gated: fact(i.gated),
                plan_first: (start && eligible).then_some(i.plan_first),
            }
        })
        .collect();
    let eligible = tasks.iter().filter(|t| t.eligible).count();
    Ok(Json(BulkPreview {
        action: action.as_str().into(),
        skipped: tasks.len() - eligible,
        eligible,
        tasks,
    }))
}

/// How long a bulk reservation may stand unsettled before a retry takes it over: 50 tasks
/// run in seconds, so one older than this was abandoned (the server stopped mid-loop).
const BULK_RESERVATION_TTL: time::Duration = time::Duration::minutes(2);

/// `POST /v1/operator/backlog/bulk`, idempotent on `request_id` through the operator request
/// ledger (as Merge is): the first call acts and stores its result, a retry answers it.
pub(super) async fn bulk_apply(
    State(state): State<AppState>,
    Extension(op): Extension<Operator>,
    b: Result<Json<BulkRequest>, JsonRejection>,
) -> ApiResult<BulkResult> {
    let b = body(b)?;
    let request_id = b
        .request_id
        .parse::<uuid::Uuid>()
        .map_err(|_| invalid("request_id must be a UUID"))?;
    let (action, ids) = bulk_input(&b.action, &b.ids)?;
    let asked = serde_json::json!({
        "action": action.as_str(),
        "ids": ids.iter().map(|i| i.to_string()).collect::<Vec<_>>(),
    });
    let mut held = false;
    if let Some(p) = state
        .store
        .operator_task_dispatch(op.token, request_id)
        .await
        .map_err(ApiError::internal)?
    {
        match recorded_bulk(&state, &op, &p, ids[0], &asked).await? {
            Some(done) => return Ok(Json(done)),
            None => held = true,
        }
    }
    let reserved = crate::store::OperatorTaskDispatch {
        token: op.token,
        request_id,
        task: ids[0],
        payload: serde_json::json!({ "bulk": asked }).to_string(),
        completed: false,
        created_at: state.clock.now(),
    };
    if !held
        && !state
            .store
            .insert_operator_task_dispatch(&reserved)
            .await
            .map_err(ApiError::internal)?
    {
        // Lost the race for the id: answer as the winner's row says.
        let p = state
            .store
            .operator_task_dispatch(op.token, request_id)
            .await
            .map_err(ApiError::internal)?
            .ok_or_else(|| ApiError::internal("bulk idempotency row disappeared"))?;
        if let Some(done) = recorded_bulk(&state, &op, &p, ids[0], &asked).await? {
            return Ok(Json(done));
        }
    }
    let applied = match state.tasks.bulk_apply(action, &ids).await {
        Ok(applied) => applied,
        Err(e) => {
            // The first read failed: nothing was done, so the id may be used again.
            state
                .store
                .settle_operator_task_dispatch(op.token, request_id, None)
                .await
                .map_err(ApiError::internal)?;
            return Err(task_err(e));
        }
    };
    let mut summary = BulkSummary {
        started: 0,
        plan_requested: 0,
        skipped: 0,
        failed: 0,
    };
    let outcomes = applied
        .into_iter()
        .map(|a| {
            let mut o = BulkTaskOutcome {
                id: a.id.to_string(),
                outcome: a.outcome.code().into(),
                reason: None,
                moved: None,
                with: None,
            };
            match a.outcome {
                BulkOutcome::Started { moved } => {
                    summary.started += 1;
                    o.moved = Some(moved);
                }
                BulkOutcome::StartedWith { with } => {
                    summary.started += 1;
                    o.with = Some(with.to_string());
                }
                BulkOutcome::PlanRequested => summary.plan_requested += 1,
                BulkOutcome::Skipped { reason } => {
                    summary.skipped += 1;
                    o.reason = Some(reason.as_str().into());
                }
                BulkOutcome::Failed => summary.failed += 1,
            }
            o
        })
        .collect();
    let done = BulkResult {
        request_id: request_id.to_string(),
        action: action.as_str().into(),
        outcomes,
        summary,
    };
    // Settled even when every task was skipped: a retry answers the same.
    let payload = serde_json::json!({ "bulk": asked, "result": done }).to_string();
    state
        .store
        .settle_operator_task_dispatch(op.token, request_id, Some(&payload))
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(done))
}

/// What a bulk request meeting the ledger row `p` of its id answers: another body or kind
/// of request, `request_id_reused`; completed, its stored result; still reserved,
/// `bulk_in_progress` unless it is older than `BULK_RESERVATION_TTL`, when this request
/// takes it over (`Ok(None)`) and runs the loop again (each task's guard skips what the
/// abandoned run already did).
async fn recorded_bulk(
    state: &AppState,
    op: &Operator,
    p: &crate::store::OperatorTaskDispatch,
    first: TaskId,
    asked: &serde_json::Value,
) -> Result<Option<BulkResult>, ApiError> {
    let stored: serde_json::Value =
        serde_json::from_str(&p.payload).unwrap_or(serde_json::Value::Null);
    if p.task != first || stored.get("bulk") != Some(asked) {
        return Err(conflict("request_id_reused"));
    }
    if p.completed {
        return serde_json::from_value(stored["result"].clone())
            .map(Some)
            .map_err(ApiError::internal);
    }
    let now = state.clock.now();
    if p.created_at + BULK_RESERVATION_TTL < now
        && state
            .store
            .take_over_operator_task_dispatch(op.token, p.request_id, p.created_at, now)
            .await
            .map_err(ApiError::internal)?
    {
        return Ok(None);
    }
    Err(conflict("bulk_in_progress"))
}

// ---------------------------------------------------------------- needs you: sources, stalls

/// A source decision's answer: 404 when the card is not open, 409 `card_changed` when the
/// source moved since it was written (nothing changed).
fn source_decided(done: Result<bool, StoreError>, what: &str) -> ApiResult<Done> {
    match done {
        Ok(true) => Ok(Json(Done { ok: true })),
        Ok(false) => Err(conflict("card_changed")),
        Err(StoreError::NotFound(_)) => Err(not_found(what)),
        Err(StoreError::Invalid(why)) => Err(invalid(why)),
        Err(e) => Err(ApiError::internal(e)),
    }
}

async fn decide_install(state: &AppState, id: &str, approve: bool) -> ApiResult<Done> {
    let id: uuid::Uuid = parse(id, "source approval")?;
    let done = crate::service::sources::decide_install_card(
        &*state.store,
        id,
        approve,
        "owner",
        state.clock.now(),
    )
    .await;
    source_decided(done, "source approval")
}

pub(super) async fn approve_source_install(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Done> {
    decide_install(&state, &id, true).await
}

pub(super) async fn reject_source_install(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Done> {
    decide_install(&state, &id, false).await
}

async fn decide_update(state: &AppState, id: &str, approve: bool) -> ApiResult<Done> {
    let id: uuid::Uuid = parse(id, "source update")?;
    let done = crate::service::sources::updates::decide(
        &*state.store,
        id,
        approve,
        "owner",
        state.clock.now(),
    )
    .await;
    source_decided(done, "source update")
}

pub(super) async fn approve_source_update(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Done> {
    decide_update(&state, &id, true).await
}

pub(super) async fn reject_source_update(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Done> {
    decide_update(&state, &id, false).await
}

fn stall_target(kind: &str, id: &str) -> Result<(crate::store::StallKind, uuid::Uuid), ApiError> {
    Ok((parse(kind, "stalled work")?, parse(id, "stalled work")?))
}

fn stall_err(e: crate::service::stalls::StallError) -> ApiError {
    use crate::service::stalls::StallError;
    match e {
        StallError::Store(e) => ApiError::internal(e),
        StallError::Message(e) => message_err(e),
        StallError::Task(e) => task_err(e),
        StallError::NoDelegation => not_found("delegation"),
        e @ StallError::NotOpen => conflict(&e.to_string()),
    }
}

/// Re-dispatch a stalled delegation from its saved brief (a high-importance note to its agent).
pub(super) async fn stall_redispatch(
    State(state): State<AppState>,
    Path((kind, id)): Path<(String, String)>,
) -> ApiResult<Done> {
    let (kind, id) = stall_target(&kind, &id)?;
    if kind != crate::store::StallKind::Delegation {
        return Err(invalid(
            "Only a delegation has a saved brief to dispatch again.",
        ));
    }
    crate::service::stalls::redispatch(
        &*state.store,
        &state.messages,
        id.into(),
        state.clock.now(),
    )
    .await
    .map_err(stall_err)?;
    Ok(Json(Done { ok: true }))
}

/// Release stalled work: a task is force released, a delegation marked lost.
pub(super) async fn stall_release(
    State(state): State<AppState>,
    Path((kind, id)): Path<(String, String)>,
) -> ApiResult<Done> {
    let (kind, id) = stall_target(&kind, &id)?;
    crate::service::stalls::release(&*state.store, &state.tasks, kind, id, state.clock.now())
        .await
        .map_err(stall_err)?;
    Ok(Json(Done { ok: true }))
}

/// Marks exactly the listed finished tasks seen; one id that does not parse refuses them all.
pub(super) async fn ack_done(
    State(state): State<AppState>,
    b: Result<Json<DoneAck>, JsonRejection>,
) -> ApiResult<Done> {
    let ids = body(b)?
        .ids
        .iter()
        .map(|id| {
            id.trim()
                .parse::<TaskId>()
                .map_err(|_| invalid(format!("bad task id {id}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if !ids.is_empty() {
        state.tasks.ack_done(&ids).await.map_err(task_err)?;
    }
    Ok(Json(Done { ok: true }))
}
