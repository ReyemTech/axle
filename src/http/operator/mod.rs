//! `/v1/operator/*` (`docs/operator-api.md`, design in
//! `docs/superpowers/specs/2026-12-23-public-operator-api-design.md`): the API a paired phone
//! or another operator client uses to act as the human. Only an operator token reaches it
//! (`fleet::admit`), and an operator token reaches nothing else but `/v1/token/revoke`.
//! Bearer only: there is no CSRF check because no cookie is read, so a browser's UI session
//! never authenticates here.
//!
//! One table, [`table`], drives both the router ([`routes`]) and the OpenAPI document
//! (`GET /v1/openapi.json`, [`openapi`]), so the two cannot drift. Each route names the least
//! [`OperatorRole`] it takes ([`require_operator`]); a token below it is a 403
//! `{"error":"insufficient_role"}`. Every request runs with `store::HUMAN_VIA` set to the
//! device's token, so the human's writes record it, and every write runs under
//! [`crate::service::autonomy::AutonomyService::changing`], as the UI's POSTs do.

mod board;
mod events;
mod handlers;
pub mod views;

use std::collections::BTreeMap;

use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get, post};
use axum::{Json, Router};
use schemars::generate::SchemaSettings;
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde_json::{Value, json};

use super::{ApiError, AppState};
use crate::domain::{OperatorRole, TokenId};
use handlers as h;
use views::*;

/// The operator behind a request, set by `require_token` for an operator token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operator {
    pub token: TokenId,
    /// `None` only for a row written without one; it passes no role check.
    pub role: Option<OperatorRole>,
    pub label: String,
}

/// Set on a request that reached the table through `/ui/api` (`ui::react`): the UI session's
/// cookie value. Such a request acts as the owner with no token, so `HUMAN_VIA` is not set
/// (history says "you", as for the classic pages), and the event stream rechecks the
/// session instead of a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiSession(pub String);

type SchemaFn = fn(&mut SchemaGenerator) -> Schema;

fn schema<T: JsonSchema>(g: &mut SchemaGenerator) -> Schema {
    g.subschema_for::<T>()
}

/// One operator route: what the router mounts and the OpenAPI document describes.
pub struct OperatorRoute {
    pub method: Method,
    /// Under `/v1`, in axum's syntax (`/operator/tasks/{id}`), which is OpenAPI's too.
    pub path: &'static str,
    pub min: OperatorRole,
    pub summary: &'static str,
    /// The query parameters (an object schema), for a `GET` that takes some.
    query: Option<SchemaFn>,
    /// The JSON body; `Empty` for a write that takes none.
    request: Option<SchemaFn>,
    response: SchemaFn,
    /// The answer is `text/event-stream`, each event's data a `response`.
    stream: bool,
    handler: fn() -> MethodRouter<AppState>,
}

macro_rules! op {
    (GET $path:literal, $min:ident, $summary:literal, $query:expr, $res:ty, $h:expr) => {
        OperatorRoute {
            method: Method::GET,
            path: $path,
            min: OperatorRole::$min,
            summary: $summary,
            query: $query,
            request: None,
            response: schema::<$res>,
            stream: false,
            handler: || get($h),
        }
    };
    (SSE $path:literal, $min:ident, $summary:literal, $res:ty, $h:expr) => {
        OperatorRoute {
            method: Method::GET,
            path: $path,
            min: OperatorRole::$min,
            summary: $summary,
            query: None,
            request: None,
            response: schema::<$res>,
            stream: true,
            handler: || get($h),
        }
    };
    (POST $path:literal, $min:ident, $summary:literal, $req:ty, $res:ty, $h:expr) => {
        OperatorRoute {
            method: Method::POST,
            path: $path,
            min: OperatorRole::$min,
            summary: $summary,
            query: None,
            request: Some(schema::<$req>),
            response: schema::<$res>,
            stream: false,
            handler: || post($h),
        }
    };
}

/// Every operator route with its least role (option C: a `device` also writes settings and
/// project autonomy; only device management and project rename/hide are the owner's).
pub fn table() -> Vec<OperatorRoute> {
    let q = |f: SchemaFn| Some(f);
    vec![
        // teammate: reads
        op!(GET "/operator/me", Teammate, "Who this token is", None, Me, h::me),
        op!(GET "/operator/projects", Teammate, "Every project", None, Projects, h::projects),
        op!(GET "/operator/tasks", Teammate, "Tasks across projects, filtered and paged",
            q(schema::<TasksQuery>), Tasks, h::tasks),
        op!(GET "/operator/tasks/{id}", Teammate, "A task with its plan, history and thread",
            None, TaskDetail, h::task),
        op!(GET "/operator/tasks/{id}/children", Teammate, "A task's subtasks", None, Tasks,
            h::children),
        op!(GET "/operator/tasks/{id}/events", Teammate, "A task's history, newest first, paged",
            q(schema::<EventsQuery>), Events, h::events),
        op!(GET "/operator/tasks/{id}/checks", Teammate,
            "The newest `axl check` run against the pushed head", None, Checks, h::checks),
        op!(GET "/operator/tasks/{id}/dispatch-targets", Device,
            "Eligible destinations for an explicit task dispatch", None, DispatchTargets,
            h::dispatch_targets),
        op!(GET "/operator/tasks/{id}/merge", Teammate,
            "Whether the stack holding the task's PR is ready to merge, and a run's progress",
            None, MergeStatusView, h::merge_status),
        op!(GET "/operator/backlog", Teammate,
            "The backlog in sections, rows and subtasks, in backlog order",
            q(schema::<BacklogQuery>), Backlog, h::backlog),
        op!(GET "/operator/backlog/bulk", Teammate,
            "What Start or Plan this would do to each of several backlog tasks",
            q(schema::<BulkQuery>), BulkPreview, h::bulk_preview),
        op!(GET "/operator/board", Teammate,
            "The board's columns with their cards, optionally one project's",
            q(schema::<board::BoardQuery>), board::Board, board::board),
        op!(GET "/operator/queue", Teammate, "Open tasks by priority, in pick order",
            q(schema::<board::QueueQuery>), board::Queue, board::queue),
        op!(GET "/operator/needs", Teammate, "What needs you now", None, Needs, h::needs),
        op!(GET "/operator/inbox", Teammate, "Your unarchived mail",
            q(schema::<InboxQuery>), Inbox, h::inbox),
        op!(GET "/operator/settings", Teammate, "Effective settings",
            q(schema::<ProjectQuery>), Settings, h::settings),
        op!(GET "/operator/autonomy", Teammate, "Each project's autonomy",
            q(schema::<ProjectQuery>), Autonomy, h::autonomy),
        op!(GET "/operator/usage", Teammate, "Token use and cost",
            q(schema::<UsageQuery>), Usage, h::usage),
        op!(GET "/operator/usage/breakdown", Teammate,
            "Token use and cost by day, project, model, harness or host",
            q(schema::<UsageBreakdownQuery>), UsageBreakdown, h::usage_breakdown),
        op!(GET "/operator/stats", Teammate, "Task counts and unread mail", None, Stats,
            h::stats),
        op!(GET "/operator/wake-pause", Teammate, "Whether wake-ups are paused", None,
            WakePauseState, h::wake_paused),
        op!(SSE "/operator/events", Teammate,
            "The scope's public events, live; resumes after `Last-Event-ID`", PublicEvent,
            events::events),
        // device: direct chats and actions
        op!(GET "/operator/chats", Device, "Read direct human–agent chats in the authenticated scope",
            q(schema::<ChatsQuery>), Chats, h::chats),
        op!(GET "/operator/chats/agents", Device,
            "Chat's agent list: each agent's state, held task, last line and unread count",
            None, ChatAgents, h::chat_agents),
        op!(GET "/operator/chats/agents/{id}", Device,
            "An agent and a page of your conversation with it, oldest first",
            q(schema::<ConversationQuery>), ChatConversation, h::chat_conversation),
        op!(POST "/operator/chats/agents/{id}/read", Device,
            "Mark the agent's newest messages to you read", Empty, ChatRead, h::chat_read),
        op!(POST "/operator/tasks", Device, "Create a task", CreateTask, TaskView,
            h::create_task),
        op!(POST "/operator/tasks/{id}/post", Device, "Post in the task's thread", Post,
            MessageView, h::post),
        op!(POST "/operator/tasks/{id}/plan/approve", Device, "Approve the plan you read",
            PlanApprove, TaskView, h::approve_plan),
        op!(POST "/operator/tasks/{id}/plan/changes", Device, "Ask for changes to the plan",
            PlanChanges, TaskView, h::request_plan_changes),
        op!(POST "/operator/tasks/{id}/request/approve", Device, "Approve a work request",
            RequestDecision, TaskView, h::approve_request),
        op!(POST "/operator/tasks/{id}/request/decline", Device, "Decline a work request",
            RequestDecision, TaskView, h::decline_request),
        op!(POST "/operator/tasks/{id}/request/reply", Device,
            "Answer a work request's requester", RequestReply, MessageView, h::reply_request),
        op!(POST "/operator/tasks/{id}/start", Device, "Start a backlog task", Empty,
            TaskView, h::start),
        op!(POST "/operator/tasks/{id}/answer", Device, "Answer a human question and resume its owner",
            HumanQuestionAnswer, TaskView, h::answer_human_question),
        op!(POST "/operator/tasks/{id}/dispatch", Device,
            "Start and dispatch a task to the selected destination", DispatchRequest,
            DispatchAccepted, h::dispatch_task),
        op!(POST "/operator/tasks/{id}/wake", Device,
            "Wake one agent about the task without reassigning it", ForceWakeRequest,
            ForceWakeAccepted, h::force_wake),
        op!(POST "/operator/tasks/{id}/merge", Device,
            "Merge the ready run of the stack holding the task's PR", MergeRequest,
            MergeAccepted, h::merge),
        op!(POST "/operator/tasks/{id}/merge/approve", Device,
            "Approve the ready run's high-risk PRs for auto-merge", MergeApprove,
            MergeApproved, h::merge_approve),
        op!(POST "/operator/tasks/{id}/merge/cancel", Device,
            "Cancel the merge run under way", Empty, Done, h::merge_cancel),
        op!(POST "/operator/queue/rank", Device,
            "Move an open task within its priority, or clear its rank", board::QueueRank,
            board::QueueRanked, board::rank_task),
        op!(POST "/operator/backlog/bulk", Device,
            "Start or Plan this on several backlog tasks, each on its own", BulkRequest,
            BulkResult, h::bulk_apply),
        op!(POST "/operator/tasks/{id}/plan-this", Device, "Plan a backlog task", Empty,
            TaskView, h::plan_this),
        op!(POST "/operator/tasks/{id}/backlog", Device, "Move a task to the backlog", Empty,
            TaskView, h::to_backlog),
        op!(POST "/operator/tasks/{id}/rank", Device,
            "Move a backlog task among its siblings, or clear its rank",
            SetRank, TaskView, h::set_rank),
        op!(POST "/operator/tasks/{id}/priority", Device, "Set a task's priority",
            SetPriority, TaskView, h::set_priority),
        op!(POST "/operator/tasks/{id}/cancel", Device, "Cancel a task", Empty, TaskView,
            h::cancel),
        op!(POST "/operator/tasks/{id}/ack", Device, "Mark a finished task seen", Empty,
            TaskView, h::ack),
        op!(POST "/operator/tasks/{id}/mark-done", Device,
            "Mark a task done as it is, skipping its remaining stages", MarkDone, TaskView,
            h::mark_done),
        op!(POST "/operator/tasks/{id}/reopen", Device,
            "Move a task back to open, its claim released", Empty, TaskView, h::reopen),
        op!(POST "/operator/tasks/{id}/pr", Device, "Link a pull request", LinkPr, TaskView,
            h::link_pr),
        op!(POST "/operator/tasks/{id}/pr/unlink", Device, "Unlink the task's pull request",
            Empty, TaskView, h::unlink_pr),
        op!(POST "/operator/tasks/{id}/advance", Device,
            "Move a delivering task to its next stage", Empty, TaskView, h::advance),
        op!(POST "/operator/tasks/{id}/recheck", Device,
            "Ask the delivery engine to observe the task's PR now", Empty, Done, h::recheck),
        op!(POST "/operator/tasks/{id}/estimate", Device,
            "Revise the task's size and capability requirements", Estimate, TaskView,
            h::estimate),
        op!(POST "/operator/tasks/{id}/projects", Device, "Add a participating project",
            AddProject, TaskView, h::add_project),
        op!(POST "/operator/tasks/{id}/related", Device, "Link another task", AddRelated,
            TaskView, h::add_related),
        op!(POST "/operator/tasks/{id}/related/{other}/remove", Device,
            "Remove the link to another task", Empty, TaskView, h::remove_related),
        op!(POST "/operator/tasks/{id}/parent", Device, "Move a top-level task under a parent",
            SetParent, TaskView, h::set_parent),
        op!(POST "/operator/tasks/{id}/spec-change/approve", Device,
            "Approve the pending spec change you read", SpecChangeDecision, TaskView,
            h::approve_spec_change),
        op!(POST "/operator/tasks/{id}/spec-change/reject", Device,
            "Reject the pending spec change you read", SpecChangeDecision, TaskView,
            h::reject_spec_change),
        op!(POST "/operator/tasks/{id}/plan/stop", Device,
            "Stop a plan's pending automatic approval", PlanStop, PlanStopped,
            h::stop_plan_auto),
        op!(POST "/operator/tasks/{id}/limit-continue/cancel", Device,
            "Cancel the owner session's reset continuation", LimitContinueCancel, Done,
            h::cancel_limit_continue),
        op!(POST "/operator/tasks/{id}/auto-merge", Device,
            "Pause or resume auto-merge on one of the task's PRs", AutoMergePause, Done,
            h::auto_merge_pause),
        op!(POST "/operator/tasks/{id}/auto-merge/approval", Device,
            "Approve one high-risk PR for auto-merge, or withdraw it", AutoMergeApproval, Done,
            h::auto_merge_approval),
        op!(POST "/operator/tasks/{id}/handoff", Device,
            "Ask the task's owner session to hand off", HandOff, Done, h::hand_off),
        op!(POST "/operator/tasks/{id}/handoff/cancel", Device,
            "Cancel the owner session's live handoff", Empty, Done, h::cancel_handoff),
        op!(POST "/operator/messages", Device, "Send a message as you", SendMessage,
            MessageView, h::send_message),
        op!(POST "/operator/inbox/{id}/archive", Device, "Archive a message", Empty, Done,
            h::archive),
        op!(POST "/operator/needs/hide", Device, "Snooze or dismiss a Needs you card",
            NeedsHide, Done, h::needs_hide),
        op!(POST "/operator/needs/unhide", Device, "Show a hidden card again", NeedsUnhide,
            Done, h::needs_unhide),
        op!(POST "/operator/sources/pending/{id}/approve", Device,
            "Approve a plugin install (or close a plugin commit card)", Empty, Done,
            h::approve_source_install),
        op!(POST "/operator/sources/pending/{id}/reject", Device,
            "Reject a plugin install (or close a plugin commit card)", Empty, Done,
            h::reject_source_install),
        op!(POST "/operator/sources/updates/{id}/approve", Device,
            "Approve a source update, or keep an automatic one", Empty, Done,
            h::approve_source_update),
        op!(POST "/operator/sources/updates/{id}/reject", Device,
            "Reject a source update, or revert an automatic one", Empty, Done,
            h::reject_source_update),
        op!(POST "/operator/stalls/{kind}/{id}/redispatch", Device,
            "Re-dispatch a stalled delegation from its saved brief", Empty, Done,
            h::stall_redispatch),
        op!(POST "/operator/stalls/{kind}/{id}/release", Device,
            "Release stalled work: force release a task, mark a delegation lost", Empty, Done,
            h::stall_release),
        op!(POST "/operator/done/ack", Device, "Mark several finished tasks seen", DoneAck,
            Done, h::ack_done),
        op!(POST "/operator/wake-pause", Device, "Pause or resume every wake-up", WakePause,
            Done, h::wake_pause),
        op!(POST "/operator/settings/set", Device, "Set a setting", SettingSet,
            SettingWritten, h::set_setting),
        op!(POST "/operator/settings/reset", Device, "Reset a setting", SettingReset,
            SettingWritten, h::reset_setting),
        op!(POST "/operator/projects/{id}/autonomy/off", Device,
            "Turn a project's autonomy off", Empty, Done, h::autonomy_off),
        op!(POST "/operator/projects/{id}/autonomy/wake-now", Device,
            "Offer a project's waiting tasks to agents now", Empty, Done, h::autonomy_wake_now),
        op!(POST "/operator/projects/{id}/reprioritize", Device,
            "File (or return) the project's reprioritize task", Reprioritize, TaskView,
            h::reprioritize),
        op!(POST "/operator/projects/{id}/released/off", Device,
            "Turn a project's Released stage off", Empty, Done, h::released_off),
        // owner: devices and projects
        op!(GET "/operator/devices", Owner, "The paired devices", None, Devices, h::devices),
        op!(POST "/operator/devices/{id}/revoke", Owner, "Revoke a paired device", Empty,
            Done, h::revoke_device),
        op!(POST "/operator/projects/{id}/rename", Owner, "Rename a project", Rename,
            ProjectView, h::rename_project),
        op!(POST "/operator/projects/{id}/hidden", Owner, "Hide or show a project", Hidden,
            ProjectView, h::set_hidden),
    ]
}

impl AppState {
    /// The task page's actions (`service::task_page`), for the classic UI and these routes.
    pub fn task_page(&self) -> crate::service::task_page::TaskPage<'_> {
        crate::service::task_page::TaskPage {
            store: &self.store,
            clock: &self.clock,
            bus: &self.bus,
            tasks: &self.tasks,
            delivery: &self.delivery,
            merger: self.merger.as_deref(),
            host: crate::delivery::engine::github::github_host(&self.config.github.api_url),
            engine_on: self.engine_handle.is_some(),
        }
    }
}

/// The operator routes, from [`table`]: each behind [`require_operator`] with its role.
pub fn routes(state: AppState) -> Router<AppState> {
    let mut by_path: BTreeMap<&str, MethodRouter<AppState>> = BTreeMap::new();
    for r in table() {
        let guarded = (r.handler)().route_layer(middleware::from_fn_with_state(
            (state.clone(), r.min),
            require_operator,
        ));
        let merged = match by_path.remove(r.path) {
            Some(m) => m.merge(guarded),
            None => guarded,
        };
        by_path.insert(r.path, merged);
    }
    by_path
        .into_iter()
        .fold(Router::new(), |router, (path, m)| router.route(path, m))
}

/// `GET /v1/openapi.json`, without a token: the description is public.
pub fn spec_routes() -> Router<AppState> {
    Router::new().route("/openapi.json", get(openapi_json))
}

/// Refuses a request whose operator is below `min`: 403 `wrong_token_kind` without an
/// operator (not reached past `fleet::admit`), 403 `insufficient_role` below `min`. Else
/// runs it as the human through this device (`HUMAN_VIA`), a write under `changing`.
async fn require_operator(
    State((state, min)): State<(AppState, OperatorRole)>,
    req: Request,
    next: Next,
) -> Response {
    let Some(op) = req.extensions().get::<Operator>() else {
        return ApiError::new(StatusCode::FORBIDDEN, "wrong_token_kind").into_response();
    };
    if !allows(op.role, min) {
        return ApiError::new(StatusCode::FORBIDDEN, "insufficient_role").into_response();
    }
    let via_ui = req.extensions().get::<UiSession>().is_some();
    let token = op.token;
    let write = req.method() != Method::GET;
    let run = async move {
        if write {
            state.autonomy.changing(next.run(req)).await
        } else {
            next.run(req).await
        }
    };
    if via_ui {
        return run.await;
    }
    crate::store::HUMAN_VIA.scope(token, run).await
}

/// Whether `role` may call a route that takes at least `min`.
fn allows(role: Option<OperatorRole>, min: OperatorRole) -> bool {
    role.is_some_and(|r| r >= min)
}

async fn openapi_json() -> Json<Value> {
    Json(openapi())
}

/// The OpenAPI 3.0 document of the operator routes: each with its least role as
/// `x-axl-min-role`, its query parameters, its JSON body and its answer.
pub fn openapi() -> Value {
    let mut g = SchemaSettings::openapi3().into_generator();
    let mut paths = serde_json::Map::new();
    for r in table() {
        let mut parameters: Vec<Value> = r
            .path
            .split('/')
            .filter_map(|seg| seg.strip_prefix('{')?.strip_suffix('}'))
            .map(|name| {
                json!({"name": name, "in": "path", "required": true,
                       "schema": {"type": "string"}})
            })
            .collect();
        if let Some(query) = r.query {
            // Its own generator: the query object is inlined, never a component.
            let mut qg = SchemaSettings::openapi3().into_generator();
            let s = query(&mut qg);
            let props = s
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(|r| r.rsplit('/').next())
                .and_then(|name| qg.definitions().get(name).cloned())
                .unwrap_or_else(|| s.to_value());
            for (name, schema) in props
                .get("properties")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
            {
                parameters.push(json!({"name": name, "in": "query", "required": false,
                                       "schema": schema}));
            }
        }
        let mut operation = json!({
            "summary": r.summary,
            "operationId": format!("{}{}", r.method.as_str().to_lowercase(),
                                   r.path.replace(['/', '{', '}', '-'], "_")),
            "x-axl-min-role": r.min.as_str(),
            "security": [{"bearer": []}],
            "parameters": parameters,
            "responses": {
                "200": {"description": "OK", "content": {
                    (if r.stream { "text/event-stream" } else { "application/json" }): {
                        "schema": (r.response)(&mut g).to_value()}}},
                "401": {"description": "No live operator token"},
                "403": {"description": "`insufficient_role` (below `x-axl-min-role`) or \
                                        `wrong_token_kind`"},
            },
        });
        if let Some(request) = r.request {
            operation["requestBody"] = json!({
                "required": true,
                "content": {"application/json": {"schema": request(&mut g).to_value()}},
            });
        }
        let item = paths
            .entry(format!("/v1{}", r.path))
            .or_insert_with(|| json!({}));
        item[r.method.as_str().to_lowercase()] = operation;
    }
    json!({
        "openapi": "3.0.3",
        "info": {
            "title": "Axle operator API",
            "version": crate::version::VERSION,
            "description": "Act as the human owner with a paired device's operator token. \
                            See docs/operator-api.md.",
        },
        "paths": paths,
        "components": {
            "schemas": g.take_definitions(true),
            "securitySchemes": {"bearer": {"type": "http", "scheme": "bearer"}},
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_order_least_first() {
        use OperatorRole::*;
        assert!(allows(Some(Owner), Device));
        assert!(allows(Some(Device), Device));
        assert!(allows(Some(Device), Teammate));
        assert!(!allows(Some(Teammate), Device));
        assert!(!allows(Some(Device), Owner));
        assert!(!allows(None, Teammate));
    }

    #[test]
    fn every_write_has_a_body_schema_and_every_route_one_answer() {
        let doc = openapi();
        let paths = doc["paths"].as_object().unwrap();
        let ops: usize = paths.values().map(|p| p.as_object().unwrap().len()).sum();
        assert_eq!(ops, table().len());
        for (path, item) in paths {
            for (method, op) in item.as_object().unwrap() {
                assert!(op["x-axl-min-role"].is_string(), "{method} {path}");
                assert_eq!(
                    method == "post",
                    op["requestBody"].is_object(),
                    "{method} {path}"
                );
            }
        }
    }
}
