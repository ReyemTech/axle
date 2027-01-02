//! The task page (spec §12): the thread, lease state, paged history, children and evidence,
//! with the human's actions on the task. Everything peer-written is rendered as escaped text.

use super::components::{Composer, Nav, PickerOptions, ProjectPicker, Shell};
use std::collections::HashMap;

use askama::Template;
use axum::Extension;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use serde::Deserialize;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::SessionCtx;
use super::usage::{compact, cost_text, tokens};
use super::views::{
    Labels, LeaseView, ProjectLabel, ProjectOption, UiError, UiResult, ago, html, lease_view,
    picker_over, project_options, state_mark,
};
use crate::delivery::stages::{acting_stage, next_enabled_after};
use crate::domain::{
    Actor, DeliveryStage, Message, MessageId, PlanState, ProjectId, Task, TaskEvent, TaskEventKind,
    TaskId, TaskStatus, WaitingOn, short_id,
};
use crate::http::AppState;
use crate::service::settings;
use crate::service::tasks::plan_words;
use crate::store::{StoreResult, TaskFilter, TaskScope, UsageFilter, UsageGroup};

/// Events per page of a task's history.
pub const EVENTS_PER_PAGE: u32 = 50;
/// Messages per page of a task's thread.
pub const THREAD_PER_PAGE: u32 = 50;

/// A point in time three ways: readable, machine (`datetime`) and relative.
pub struct Stamp {
    pub text: String,
    pub iso: String,
    pub ago: String,
}

impl Stamp {
    pub fn new(now: OffsetDateTime, t: OffsetDateTime) -> Self {
        let utc = t.to_offset(time::UtcOffset::UTC);
        Self {
            text: format!(
                "{:04}-{:02}-{:02} {:02}:{:02} UTC",
                utc.year(),
                u8::from(utc.month()),
                utc.day(),
                utc.hour(),
                utc.minute()
            ),
            iso: t.format(&Rfc3339).unwrap_or_default(),
            ago: ago(now, t),
        }
    }
}

/// One message as the UI shows it: sender and recipient labels, body as peer text.
pub struct MessageView {
    pub id: String,
    pub from: String,
    pub project: Option<ProjectLabel>,
    pub to: String,
    pub subject: Option<String>,
    pub body: String,
    pub preview: String,
    pub importance: &'static str,
    pub at: Stamp,
    /// The thread it belongs to: `(task id, title)`.
    pub task: Option<(String, String)>,
    /// `sent` / `delivered` / `read` / `replied`, where shown.
    pub receipt: Option<&'static str>,
    /// For the human inbox: not yet read.
    pub unread: bool,
    /// Link to open it in the inbox reader.
    pub href: String,
    /// `message`, `plan` or `system`.
    pub kind: &'static str,
    /// Written by an agent (not the human): shown with the peer frame.
    pub agent_written: bool,
    /// Quick replies the sending agent offered the human (peer text, escaped on render).
    pub options: Vec<String>,
    /// The agent that wrote it, for "Message this agent".
    pub from_agent: Option<String>,
}

impl MessageView {
    /// The body as safe HTML from its markdown (see [`super::markdown`]).
    pub fn body_html(&self) -> String {
        super::markdown::render(&self.body, Some(&format!("msg-{}", self.id)))
    }
}

/// The first 140 characters of a body, on one line.
fn preview(body: &str) -> String {
    let flat = body.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(140) {
        Some((cut, _)) => format!("{}…", &flat[..cut]),
        None => flat,
    }
}

pub(super) async fn message_view(
    labels: &mut Labels<'_>,
    now: OffsetDateTime,
    m: &Message,
) -> StoreResult<MessageView> {
    let task = match m.task_id {
        Some(t) => labels
            .task_title(t)
            .await?
            .map(|title| (t.to_string(), title)),
        None => None,
    };
    Ok(MessageView {
        id: m.id.to_string(),
        from: labels.actor_label(m.from).await?,
        project: m.project_id.map(|p| labels.project(p)),
        to: labels.address_label(m.to).await?,
        subject: m.subject.clone().filter(|s| !s.trim().is_empty()),
        preview: preview(&m.body),
        body: m.body.clone(),
        importance: m.importance.as_str(),
        at: Stamp::new(now, m.created_at),
        task,
        receipt: None,
        unread: false,
        href: format!("/ui/activity?view=all&m={}", m.id),
        kind: m.kind.as_str(),
        agent_written: matches!(m.from, Actor::Agent(..)),
        options: m.options.clone(),
        from_agent: match m.from {
            Actor::Agent(a, _) => Some(a.to_string()),
            Actor::Human => None,
        },
    })
}

pub struct EventView {
    pub kind: String,
    pub actor: String,
    pub at: Stamp,
    pub note: Option<String>,
    /// For child events, the child's title.
    pub child: Option<String>,
    /// A link the event points at, and its words (a `handed_off` event: View handoff).
    pub link: Option<(String, &'static str)>,
}

/// What a `done` event recorded as proof of the work.
#[derive(Default, Deserialize)]
pub struct Evidence {
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub changed_files: Vec<String>,
    #[serde(default)]
    pub tests: Vec<String>,
    #[serde(default)]
    pub links: Vec<String>,
}

/// A link to another task, as this task's page lists it.
pub struct RelatedLink {
    pub id: String,
    /// The link in words, before the other task's title (e.g. "duplicate of").
    pub label: &'static str,
    pub kind: &'static str,
    pub status: &'static str,
    pub project: ProjectLabel,
    pub title: String,
}

/// One `blocked-by` link in the task page's Blocked by or Blocks list.
pub struct DependencyLink {
    pub id: String,
    pub short_id: String,
    /// The other task's status (`open`, `claimed`, …).
    pub status: &'static str,
    pub project: ProjectLabel,
    pub title: String,
    /// The link's state in words: `waiting` while the blocker is unsatisfied, else how it was
    /// satisfied (`merged`, `done`, `cancelled`). The blocker is the other task in Blocked by,
    /// this task in Blocks.
    pub state: &'static str,
    /// The stage the link waits for (`merged`, `released`, `deployed`, `done`).
    pub until: &'static str,
    /// "Waits for axl-x to be released (merged now)": the blocker, the stage the link waits
    /// for and where the blocker is now. Axle's own words (ids and stages only).
    pub label: String,
    /// The blocker's released version, linked to its release page when that is `https`.
    pub release: Option<super::signals::LinkChip>,
}

/// The Dependencies panel's Blocked by or Blocks list (shown only when it has links).
pub struct DependencyGroup {
    pub label: &'static str,
    /// `blocked-by` or `blocks`.
    pub key: &'static str,
    pub tip: &'static str,
    pub links: Vec<DependencyLink>,
}

/// How a blocker stands: `waiting`, or `done` / `cancelled`, or the own delivery stage that
/// satisfied it while still open or delivering (`merged`, `released`, `deployed`).
fn dependency_state(
    blocker: &Task,
    satisfied: bool,
    stage: Option<crate::domain::DeliveryStage>,
) -> &'static str {
    match blocker.status {
        _ if !satisfied => "waiting",
        TaskStatus::Done => "done",
        TaskStatus::Cancelled => "cancelled",
        _ => stage.map_or("merged", |s| s.as_str()),
    }
}

/// "Waits for axl-x to be released (merged now)" for a dependency on `blocker`.
fn dependency_label(blocker: &Task, d: &crate::service::tasks::Dependency) -> String {
    let now = match blocker.status {
        TaskStatus::Done | TaskStatus::Cancelled => blocker.status.as_str(),
        _ => d.blocker_stage.map_or("not merged", |s| s.as_str()),
    };
    format!(
        "Waits for {} to be {} ({now} now)",
        crate::domain::short_id(blocker.id),
        d.until.words()
    )
}

/// The Link a task form after a refusal: the reason and what was typed, kept in the form.
#[derive(Default)]
pub struct LinkForm {
    pub error: Option<String>,
    pub task: String,
    pub kind: String,
    /// The stage a dependency waits for; empty for the default.
    pub until: String,
}

pub struct ChildLink {
    pub id: String,
    pub status: &'static str,
    pub project: ProjectLabel,
    pub title: String,
    pub owner: Option<String>,
    /// The version the subtask was released in (its observed Released stage), if any.
    pub release: Option<super::signals::LinkChip>,
}

/// The latest plan of a task, for the plan panel.
pub struct PlanView {
    /// The plan message's id, sent back with a decision.
    pub id: String,
    pub from: String,
    pub at: Stamp,
    pub body: String,
    /// The lettered options the plan offers, as quick replies that approve it.
    pub options: Vec<String>,
    /// The model it was written on, in words (`plan_model_words`).
    pub model: String,
    /// Its acceptance specs (agent-written), shown as a table under it.
    pub specs: Vec<crate::service::specs::Spec>,
    /// A reprioritize plan's order as approving would apply it now.
    pub order: Option<crate::service::rank::Preview>,
}

/// Approved acceptance specs with their latest check report, when one exists.
pub struct SpecsView {
    pub rows: Vec<SpecResultView>,
    /// The first approved spec still holding auto-complete at the current PR head.
    pub pending: Option<String>,
}

pub struct SpecResultView {
    pub spec: crate::service::specs::Spec,
    pub status: &'static str,
    pub head: Option<String>,
    pub at: Option<Stamp>,
}

impl PlanView {
    /// The plan as safe HTML from its markdown (see [`super::markdown`]).
    pub fn body_html(&self) -> String {
        super::markdown::render(&self.body, Some(&format!("plan-{}", self.id)))
    }
}

/// The Blocked panel: why, who and since when, what it waits on and what would unblock it.
pub struct BlockedView {
    /// Agent-written (`None`: blocked before reasons were kept, and none was found).
    pub reason: Option<String>,
    pub by: Option<String>,
    pub since: Option<Stamp>,
    /// `none`, `human`, `task` or `external`.
    pub waiting_kind: &'static str,
    /// For `task`: the awaited task's id, title and live status.
    pub waiting_task: Option<WaitingTask>,
    /// For `external`: agent-written.
    pub waiting_text: Option<String>,
    /// Agent-written.
    pub unblock: Option<String>,
    pub ask: Option<String>,
    pub options: Vec<String>,
    pub question_revision: Option<i64>,
    pub stale: bool,
}

pub struct WaitingTask {
    pub id: String,
    pub title: String,
    pub status: &'static str,
    /// `cancelled`: it will never unblock this task.
    pub cancelled: bool,
}

impl BlockedView {
    /// The reason as safe HTML from its markdown (see [`super::markdown`]).
    pub fn reason_html(&self) -> Option<String> {
        self.reason
            .as_deref()
            .map(|r| super::markdown::render(r, Some("blocked")))
    }
}

async fn blocked_view(
    store: &dyn crate::store::Store,
    now: OffsetDateTime,
    task: &Task,
    owner: Option<&str>,
) -> StoreResult<Option<BlockedView>> {
    if task.status != TaskStatus::Blocked {
        return Ok(None);
    }
    let block = task.block.as_ref();
    let waiting = block.and_then(|b| b.waiting_on.as_ref());
    let waiting_task = match waiting.and_then(WaitingOn::task) {
        Some(id) => store.get_task(id).await?.map(|w| WaitingTask {
            id: w.id.to_string(),
            title: w.title,
            status: w.status.as_str(),
            cancelled: w.status == TaskStatus::Cancelled,
        }),
        None => None,
    };
    let question_stale_days = crate::service::settings::effective(store, Some(task.project_id))
        .await?
        .question_stale_days();
    let stale_at = block
        .and_then(|b| b.question_since)
        .zip(question_stale_days)
        .map(|(since, days)| since + time::Duration::days(days));
    Ok(Some(BlockedView {
        reason: block.map(|b| b.reason.clone()),
        by: owner.map(str::to_string),
        since: block.and_then(|b| b.since).map(|t| Stamp::new(now, t)),
        waiting_kind: waiting.map_or("none", WaitingOn::kind),
        waiting_task,
        waiting_text: waiting.and_then(WaitingOn::text).map(str::to_string),
        unblock: block.and_then(|b| b.unblock.clone()),
        ask: block.and_then(|b| b.ask.clone()),
        options: block.map_or_else(Vec::new, |b| b.options.clone()),
        question_revision: block.and_then(|b| b.ask.as_ref().map(|_| b.question_revision)),
        stale: stale_at.is_some_and(|at| now >= at),
    }))
}

pub struct TaskView {
    pub id: String,
    pub title: String,
    pub source_link: Option<String>,
    /// The standing job the task came through: its name and its row on Standing jobs.
    pub standing_job: Option<(String, String)>,
    pub status: &'static str,
    pub aspect: &'static str,
    pub label: &'static str,
    pub wake_reasons: Vec<WakeReasonView>,
    pub expected_prs: Option<i64>,
    /// Whether the task has the plan gate, and where its plan is, in words.
    pub requires_plan: bool,
    pub plan_words: &'static str,
    /// The plan awaits the human's decision.
    pub can_decide: bool,
    /// Participating projects besides the lead.
    pub also: Vec<ProjectLabel>,
    /// A top-level task that is not closed: projects can be added.
    pub can_add_project: bool,
    /// A top-level task with no extra projects: it can be moved under a parent.
    pub can_move: bool,
    pub project: ProjectLabel,
    pub created_by: String,
    pub created_at: Stamp,
    pub parent: Option<(String, String)>,
    pub owner: Option<String>,
    /// The lease, in words.
    pub lease: String,
    /// Why nobody was woken for this waiting task (its current `not_routed` event's note).
    pub not_routed: Option<String>,
    /// The running lease of a claimed task, drawn as a bar.
    pub lease_bar: Option<LeaseView>,
    pub eligibility: Option<String>,
    pub can_release: bool,
    pub can_cancel: bool,
    /// `open`, `claimed`, `blocked` or `review`: the human can mark it done (a `delivering`
    /// task has its own **Mark done** in the Delivery panel).
    pub can_mark_done: bool,
    /// What the task's sessions used, when anything was reported.
    pub usage: Option<UsageLine>,
    /// Where the task's work lives, when a session reported it or it was set.
    pub workspace: Option<WorkspaceView>,
    /// The task's priority (`low`, `normal`, `high`, `urgent`).
    pub priority: &'static str,
    pub size: &'static str,
    pub requirements: Vec<String>,
    pub estimate_rationale: Option<String>,
    /// Not done or cancelled: the human can change the priority.
    pub can_set_priority: bool,
    /// Sent from the backlog to be planned only.
    pub plan_only: bool,
    /// Plan this applies: in the backlog without an approved plan.
    pub can_plan_this: bool,
    /// How many tasks Start moves (0: it does not apply), and how many of them wait on a
    /// blocker still in the backlog.
    pub starts: (u32, u32),
    /// Move to backlog applies: open, or being planned from the backlog.
    pub can_move_to_backlog: bool,
    /// The doc names the task links (names only).
    pub docs: Vec<String>,
}

pub struct WakeReasonView {
    pub at: Stamp,
    pub trigger: String,
    pub outcome: String,
    pub reason: String,
}

/// The task page's Workspace line (display only). Path and branch are agent-reported text.
pub struct WorkspaceView {
    pub host: String,
    pub path: String,
    pub branch: Option<String>,
    /// How it was recorded, in words.
    pub source: &'static str,
    pub updated: Stamp,
    /// No clean push is recorded and no PR is open: the work is only on this host
    /// (`stalls::unpushed_workspace`).
    pub unpushed: bool,
}

/// The task page's one-line usage summary and where it links.
pub struct UsageLine {
    pub text: String,
    pub href: String,
}

/// The usage line for `id` (its subtasks included when it has any); `None` without usage.
/// It shows tokens, cost or both, per `ui.usage_display` for the task's project.
async fn usage_line(
    state: &AppState,
    id: TaskId,
    project: ProjectId,
    subtasks: bool,
) -> StoreResult<Option<UsageLine>> {
    let filter = UsageFilter {
        task: Some(TaskScope::Task { id, subtasks }),
        ..UsageFilter::default()
    };
    let rows = state.usage.summary(&filter, UsageGroup::Total).await?;
    let Some(row) = rows.into_iter().find(|r| r.requests > 0) else {
        return Ok(None);
    };
    // "$3.40 est. + 2 no price" reads "$3.40 API-equivalent est. + 2 no price"; an all-unpriced
    // task is just "no price".
    let mut cost = cost_text(&row);
    if cost != "no price" {
        let at = cost
            .find(" est.")
            .or_else(|| cost.find(" + "))
            .unwrap_or(cost.len());
        cost.insert_str(at, " API-equivalent");
    }
    let show = settings::effective_or_defaults(&*state.store, Some(project))
        .await
        .usage_display();
    let mut parts = Vec::with_capacity(3);
    if show.tokens {
        parts.push(format!("{} tokens", compact(tokens(&row))));
    }
    if show.cost {
        parts.push(cost);
    }
    parts.push(format!(
        "{} session{}",
        row.sessions,
        if row.sessions == 1 { "" } else { "s" }
    ));
    let mut text = format!("Usage {}", parts.join(" \u{b7} "));
    if subtasks {
        text.push_str(" \u{b7} incl. subtasks");
    }
    Ok(Some(UsageLine {
        text,
        href: format!("/ui/usage?task={id}&group=agent&range=all"),
    }))
}

/// One enabled stage on the Delivery panel's timeline.
pub struct StageRow {
    pub label: &'static str,
    /// `reached`, `implied` or `waiting`.
    pub state: &'static str,
    pub at: Option<Stamp>,
    /// "implied by <later stage>" for an implied row.
    pub note: Option<String>,
    /// The PR link, on the In PR row.
    pub pr: Option<PrLink>,
    /// `stage.as_str()`, for the row's `data-stage`.
    pub key: &'static str,
    /// `v1.4.2` or `production v1.4.2` and the release or deploy link (generic signals).
    pub signal: Option<super::signals::LinkChip>,
}

/// An open follow-up subtask on the task's PR (`service::delivery::followup`): "Follow-up
/// on PR #12 (CI): claimed by codex@mini", or "open, not claimed yet".
pub struct FollowupLine {
    pub href: String,
    pub text: String,
    /// `claimed` or `open`, for the line's `data-followup`.
    pub state: &'static str,
}

pub struct PrLink {
    pub url: String,
    pub text: String,
}

/// The Delivery panel: the short id, the timeline and the actions that apply now.
pub struct DeliveryPanel {
    pub short_id: String,
    pub rows: Vec<StageRow>,
    /// The PR link shown on its own: set when no In PR row carries it (no stages, or a
    /// project whose enabled stages leave In PR out).
    pub pr: Option<PrLink>,
    pub can_link: bool,
    pub can_unlink: bool,
    /// The task is `delivering` and its own stage has an enabled stage after it.
    pub can_advance: bool,
    /// The task is `delivering`: Mark done applies.
    pub can_move: bool,
    /// Why the last action was refused.
    pub error: Option<String>,
    /// The open PR's review work: "Open PR to merge" and its status line.
    pub review: Option<super::delivery::ReviewStatus>,
    /// The open PR's review findings, split by `review.blocking_severity`.
    pub findings: Option<super::delivery::Findings>,
    /// **Merge PR** (`delivery.allow_ui_merge`): `None` hides it; otherwise why it is
    /// disabled, if it is.
    pub merge: Option<crate::service::delivery::merge::MergeOffer>,
    /// "Queued #2 · awaiting checks" while the open PR is in its merge queue, from the
    /// delivery engine's last read (`TaskPr::merge_queue`).
    pub queue_state: Option<String>,
    /// Several PRs mention the short id: "2 PRs mention axl-… — link one".
    pub candidates: Vec<crate::service::delivery::github::CandidatePr>,
    /// The GitHub source can be asked to read this task's PR now.
    pub can_recheck: bool,
    /// "Recheck requested" after Recheck now: the text and its flash tone (`ok` or `warn`).
    pub notice: Option<(&'static str, &'static str)>,
    /// The CI and merge links of the In PR and Merged rows.
    pub checks_url: Option<String>,
    pub merge_url: Option<String>,
    /// What stalls the task in In PR ("PR closed unmerged").
    pub stalled: Option<String>,
    /// Its open follow-up subtasks and who holds each (set by the page from its children;
    /// finished ones show in the history).
    pub followups: Vec<FollowupLine>,
    /// A merge into a stack parent's branch that waits for the parent: "Merged into #12's
    /// branch; follows #12".
    pub follows: Option<String>,
}

fn pr_link(pr: &crate::domain::TaskPr) -> PrLink {
    PrLink {
        url: pr.url.clone(),
        text: pr
            .number
            .map_or_else(|| pr.url.clone(), |n| format!("PR #{n}")),
    }
}

async fn delivery_panel(
    state: &AppState,
    task: &Task,
    now: OffsetDateTime,
    error: Option<String>,
    notice: Option<(&'static str, &'static str)>,
) -> UiResult<DeliveryPanel> {
    let view = state
        .delivery
        .view(task)
        .await
        .map_err(|e| UiError::Internal(e.to_string()))?;
    let (enabled, pr, timeline) = match view {
        Some(v) => (v.stages_enabled, v.pr, v.timeline),
        // No stages: the panel still shows a PR linked by hand (`task_update` / Link PR).
        // The timeline is still read: it is the task's own stage for the unlink check.
        None => (
            Vec::new(),
            state.store.task_pr(task.id).await?,
            state.store.task_stages(task.id).await?,
        ),
    };
    let rows = enabled
        .iter()
        .map(|stage| {
            let row = timeline.iter().find(|r| r.stage == *stage);
            let state = match row {
                Some(r) if r.implied => "implied",
                Some(_) => "reached",
                None => "waiting",
            };
            let note = row.filter(|r| r.implied).and_then(|r| {
                timeline
                    .iter()
                    .filter(|t| !t.implied && t.stage > r.stage)
                    .min_by_key(|t| t.stage)
                    .map(|t| format!("implied by {}", t.stage.label()))
            });
            StageRow {
                key: stage.as_str(),
                signal: row.and_then(super::signals::stage_detail),
                label: stage.label(),
                state,
                at: row.map(|r| Stamp::new(now, r.reached_at)),
                note,
                pr: pr
                    .as_ref()
                    .filter(|_| *stage == DeliveryStage::InPr)
                    .map(pr_link),
            }
        })
        .collect();
    let open = !matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled);
    let delivering = task.status == TaskStatus::Delivering;
    // The actions start from the task's own stage (`acting_stage`), as the service and the
    // store's guards read it: a delivering parent shows its children's stage, which can be
    // ahead of or behind its own PR.
    let acting = acting_stage(
        pr.is_some(),
        timeline.iter().map(|r| r.stage).max(),
        task.delivery_stage,
    );
    let merged = acting >= Some(DeliveryStage::Merged);
    let github = pr.as_ref().filter(|p| p.number.is_some());
    // The rows of the PR's stack parents, for where a merge went (`landing`).
    let known = match github.filter(|p| p.state == crate::domain::PrState::Merged) {
        Some(p) => {
            crate::service::delivery::landing::lineage(&*state.store, std::slice::from_ref(p))
                .await?
        }
        None => Vec::new(),
    };
    // A stall reads every PR of the stack (`stack_stall`), naming a stuck PR other than
    // the one shown.
    let stalled = match github {
        Some(shown) => {
            let stack = state.store.task_prs(&[task.id]).await?;
            let known = super::delivery::merged_lineage(&*state.store, &stack).await?;
            crate::service::delivery::github::stack_stall(&stack, task.delivery_stage, &known)
                .map(|(p, s)| ((p.url != shown.url).then_some(p.number).flatten(), s))
        }
        None => None,
    };
    let candidates = match (&state.engine_handle, &pr) {
        (Some(engine), None) => engine.candidates(task.id),
        _ => Vec::new(),
    };
    let tracked = !enabled.is_empty();
    let effective = settings::effective_or_defaults(&*state.store, Some(task.project_id)).await;
    let findings = match github.filter(|p| open && p.state == crate::domain::PrState::Open) {
        Some(p) => {
            let rows = state.store.review_findings(task.id).await?;
            // Which findings are re-raised needs the PR's snapshot: read only when there
            // is a finding to label.
            let re_raised = if rows.is_empty() {
                std::collections::HashSet::new()
            } else {
                super::delivery::re_raised_comments(
                    &*state.store,
                    &crate::delivery::engine::github::github_host(&state.config.github.api_url),
                    p,
                )
                .await
            };
            super::delivery::findings(&rows, effective.blocking_severity(), &re_raised)
        }
        None => None,
    };
    let queue_state = github
        .filter(|_| open)
        .and_then(super::delivery::queue_words)
        .map(|(text, state)| format!("{text} · {state}"));
    Ok(DeliveryPanel {
        review: github.filter(|_| open).and_then(|p| {
            super::delivery::review_status(
                p,
                if effective.review_request_as() == "none" {
                    0
                } else {
                    effective.review_max_rounds()
                },
            )
        }),
        findings,
        candidates,
        can_recheck: tracked && open && github.is_some() && state.engine_handle.is_some(),
        notice,
        merge: state
            .delivery
            .merge_offer(task, state.merger.as_deref())
            .await
            .map_err(|e| UiError::Internal(e.to_string()))?,
        queue_state,
        checks_url: github
            .filter(|p| p.checked_at.is_some())
            .map(|p| format!("{}/checks", p.url)),
        merge_url: github.and_then(|p| {
            p.merge_commit_sha
                .as_deref()
                .filter(|s| {
                    p.state == crate::domain::PrState::Merged
                        && s.bytes().all(|b| b.is_ascii_hexdigit())
                })
                .map(|sha| format!("https://github.com/{}/commit/{sha}", p.repo))
        }),
        stalled: stalled.map(|(n, s)| match s {
            crate::service::delivery::github::Stall::ClosedUnmerged => {
                "PR closed unmerged: link another PR, mark the task done or force release it."
                    .to_string()
            }
            crate::service::delivery::github::Stall::ParentClosed { parent, closed } => {
                // Another PR of the stack than the one shown is named.
                let lead = n.map_or_else(|| "Merged".into(), |n| format!("PR #{n} merged"));
                format!(
                    "{lead} into #{parent}'s branch, but #{closed} was closed \
                         unmerged, so the work never reached the default branch: link another \
                         PR, mark the task done or force release it."
                )
            }
            crate::service::delivery::github::Stall::MergedInto(b) => format!(
                "Merged into {b}, not the default branch: link another PR, mark the task \
                     done or force release it."
            ),
        }),
        follows: github.and_then(|p| {
            crate::service::delivery::github::follows_note(p, task.delivery_stage, &known)
        }),
        short_id: short_id(task.id),
        followups: Vec::new(),
        rows,
        can_unlink: pr.is_some() && open && !delivering && !merged,
        pr: pr
            .as_ref()
            .filter(|_| !enabled.contains(&DeliveryStage::InPr))
            .map(pr_link),
        can_link: open,
        can_advance: delivering && next_enabled_after(&enabled, acting).is_some(),
        can_move: delivering,
        error,
    })
}

#[derive(Template)]
#[template(path = "task.html")]
struct TaskPage {
    delivery: DeliveryPanel,
    /// The newest `axl check` run against the pushed head; `None` with neither.
    checks: Option<super::checks::ChecksPanel>,
    /// "What Axle did and why": the delivery engine's newest decision per PR and rule.
    engine: Vec<EngineDecisionRow>,
    /// "Why this did not auto-merge" and each PR's Pause auto-merge, while auto-merge is
    /// not off for the project.
    auto_merge: Option<super::auto_merge::AutoMergePanel>,
    /// "Your merge request": the owner's run under way (or stopped) on this task's stack.
    owner_merge: Option<crate::service::delivery::owner_merge::MergeStatus>,
    /// **Run on fleet** and the task's fleet runs; `None` with no node and no run.
    fleet: Option<super::fleet::TaskFleetPanel>,
    shell: Shell,
    /// The single post box at the foot of the task thread.
    composer: Composer,
    /// The high-importance answer shown when the task is blocked on its owner.
    blocked_composer: Option<Composer>,
    task: TaskView,
    /// Registry links explicitly enabled for this task's project.
    extension_links: Vec<ExtensionTaskLink>,
    /// Hand off / Cancel handoff beside the owner, and its session's handoff state.
    owner_handoff: Option<super::handoff::OwnerHandoff>,
    limit_wait: Option<LimitWaitView>,
    /// The holder's agent, for "Message this agent" (`/ui/chat/{agent}`).
    chat_with: Option<String>,
    /// What the live region re-fetches: this page, with its pagination cursors.
    refresh: String,
    thread: Vec<MessageView>,
    events: Vec<EventView>,
    /// Link to the next (older) page of events.
    older: Option<String>,
    /// Whether this is a later page of the history.
    paged: bool,
    /// Link to the previous (earlier) page of the thread.
    earlier: Option<String>,
    /// Whether this is an earlier page of the thread.
    thread_paged: bool,
    children: Vec<ChildLink>,
    /// Subtasks not `done` or `cancelled`: **Mark done** asks whether to close them too.
    open_children: usize,
    related: Vec<RelatedLink>,
    /// The tasks this one is blocked by, then the tasks it blocks (`blocked-by` links); a
    /// list with no links is left out.
    dependencies: Vec<DependencyGroup>,
    /// The Link a task form's refusal and values (empty on a plain render).
    link_form: LinkForm,
    /// The task's live declared paths (advisory file reservations), agent-written.
    paths: Vec<String>,
    /// The files its open PR changes (`pr` reservations), as globs; `pr_paths_pr` is the PR.
    pr_paths: Vec<String>,
    pr_paths_pr: Option<i64>,
    /// The PR's list was cut at `MAX_PR_FILES`.
    pr_paths_cut: bool,
    /// Other live tasks in the project whose reservations overlap `paths`.
    overlaps: Vec<OverlapRow>,
    /// Other live tasks whose branches change the same files as this one's (hunks).
    regions: Vec<RegionRow>,
    delegations: Vec<DelegationRow>,
    /// The findings-board notes linked to this task, agent-written.
    findings: Vec<super::knowledge::TaskFindingRow>,
    evidence: Option<Evidence>,
    plan: Option<PlanView>,
    specs: Option<SpecsView>,
    /// The holder's spec change that waits on the owner (a claimed task only).
    spec_change: Option<super::needs::SpecChangeView>,
    /// A decision was refused because the plan changed.
    plan_changed: bool,
    /// The latest plan's automatic approval, while it waits on the owner.
    plan_auto: Option<super::plan_auto::AutoChip>,
    /// What a late Stop found: Axle had approved already, or nothing was pending.
    auto_outcome: Option<&'static str>,
    blocked: Option<BlockedView>,
    /// Projects that can still be added.
    addable: Vec<ProjectOption>,
    /// The project a subtask is created in (the task's or one it spans).
    child_picker: ProjectPicker,
    /// The project to add, from `addable`.
    add_project_picker: ProjectPicker,
    /// The Link a task picker's first options (it searches `task_src` for the rest).
    link_targets: PickerOptions,
    /// The Move under a parent picker's first options.
    parent_targets: PickerOptions,
    /// The task pickers' server search.
    task_src: String,
    /// **Wake…**, whose panel (`GET /ui/tasks/{id}/wake`) loads when it is opened: not for
    /// a done, cancelled or backlog task.
    can_wake: bool,
}

/// The task page's Wake panel, loaded when **Wake…** is opened: who **Wake** wakes (the same
/// choice `force_wake` makes, as a dry run), and **Choose…**'s picker.
#[derive(Template)]
#[template(path = "_task_wake.html")]
struct WakePanel {
    task_id: String,
    csrf: String,
    /// Wake-ups are paused: Wake shows, disabled.
    paused: bool,
    /// Names who **Wake** wakes; `None` when nobody can be (`why`).
    title: Option<String>,
    why: Option<String>,
    /// Holder only (when held), then the eligible idle agents.
    choices: PickerOptions,
}

/// Whether the task page offers **Wake…** for `task`.
fn wakeable(task: &Task) -> bool {
    !matches!(
        task.status,
        TaskStatus::Done | TaskStatus::Cancelled | TaskStatus::Backlog
    )
}

/// `GET /ui/tasks/{id}/wake`: the Wake panel (see [`WakePanel`]).
pub async fn wake_panel(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Path(id): Path<String>,
) -> UiResult<Response> {
    use crate::service::wake::force::{ChosenBy, ForceTarget, ForceWakeError};
    let id: TaskId = id.parse().map_err(|_| UiError::NotFound("No such task."))?;
    let task = state
        .store
        .get_task(id)
        .await?
        .ok_or(UiError::NotFound("No such task."))?;
    let (title, why, paused) = match state.wake.force_choice(&task, ForceTarget::Default).await {
        Ok(c) => {
            let who = match c.chosen_by {
                ChosenBy::Holder => ", the holder",
                _ if c.holder_offline => ": the holder is offline",
                _ => ", who is available",
            };
            (Some(format!("Wake {}{who}?", c.label())), None, false)
        }
        Err(ForceWakeError::Paused) => (None, None, true),
        Err(ForceWakeError::NoTarget(why)) => (None, Some(format!("Nobody to wake: {why}")), false),
        Err(ForceWakeError::NotWakeable) => (
            None,
            Some("This task is done, cancelled or in the backlog.".into()),
            false,
        ),
        Err(ForceWakeError::Store(e)) => return Err(UiError::Internal(e.to_string())),
        Err(e) => (None, Some(e.code().replace('_', " ")), false),
    };
    let mut choices = PickerOptions::new();
    if wakeable(&task) && !paused {
        if task.owner_session_id.is_some() {
            choices = choices.option("holder", "Holder only", false);
        }
        for (agent, _) in state.wake.eligible_idle_agents(&task).await? {
            choices = choices.option(
                agent.id,
                format!(
                    "{} ({})",
                    crate::service::autonomy::limits::harness_name(&agent.harness),
                    agent.host
                ),
                false,
            );
        }
    }
    html(&WakePanel {
        task_id: id.to_string(),
        csrf: session.csrf,
        paused,
        title,
        why,
        choices,
    })
}

struct LimitWaitView {
    id: String,
    text: String,
}

fn format_reset_local(at: OffsetDateTime, offset: time::UtcOffset) -> String {
    let local = at.to_offset(offset);
    let day = match local.weekday() {
        time::Weekday::Monday => "Mon",
        time::Weekday::Tuesday => "Tue",
        time::Weekday::Wednesday => "Wed",
        time::Weekday::Thursday => "Thu",
        time::Weekday::Friday => "Fri",
        time::Weekday::Saturday => "Sat",
        time::Weekday::Sunday => "Sun",
    };
    format!("{day} {:02}:{:02}", local.hour(), local.minute())
}

#[derive(Debug)]
struct ExtensionTaskLink {
    label: String,
    href: String,
}

impl TaskPage {
    /// What Mark done does, for its confirm dialog.
    fn mark_done_consequence(&self) -> String {
        match &self.task.owner {
            Some(o) => format!(
                "It is recorded as done by you, and {o} loses the claim. Your note goes into \
                 its history."
            ),
            None => "It is recorded as done by you. Your note goes into its history.".into(),
        }
    }

    /// What Start does, for its confirm dialog (a Start that moves more than this task).
    fn start_consequence(&self) -> String {
        let (n, gated) = self.task.starts;
        let mut s = format!(
            "Starts {n} tasks: each subtask without subtasks of its own becomes work agents can \
             claim, as the wake queue places it under the usual caps; a task with subtasks \
             waits as their container."
        );
        if gated > 0 {
            s.push_str(&format!(
                " {gated} {} blocked by tasks still in the backlog and wait for them.",
                if gated == 1 { "is" } else { "are" }
            ));
        }
        s
    }

    /// What Force release does, for its confirm dialog.
    fn release_consequence(&self) -> String {
        let base = match &self.task.owner {
            Some(o) => format!("{o} loses the claim; the task reopens for any agent to claim."),
            None => "Its owner loses the claim; the task reopens for any agent to claim.".into(),
        };
        match self.task.workspace.as_ref().filter(|w| w.unpushed) {
            Some(w) => format!(
                "{base} {}",
                super::needs::lost_work_warning(&format!("{}:{}", w.host, w.path))
            ),
            None => base,
        }
    }
}

/// One row of "What Axle did and why". `reason` can quote GitHub text; askama escapes it.
pub struct EngineDecisionRow {
    pub pr: String,
    pub rule: String,
    pub decision: String,
    pub reason: super::reason::ReasonView,
    /// The outcome in words, from mode and outcome together (`pending (retrying)`).
    pub outcome: &'static str,
    /// The stored outcome word, for the chip's `outcome-{word}` class.
    pub outcome_word: &'static str,
    pub at: Stamp,
}

impl EngineDecisionRow {
    fn of(
        now: OffsetDateTime,
        rules: &crate::delivery::engine::registry::RuleRegistry,
        a: crate::store::EngineAction,
    ) -> Self {
        use crate::store::DecisionKind;
        Self {
            pr: format!("{}#{}", a.key.repo_path, a.key.number),
            rule: rules.label_or_id(&a.rule),
            decision: match (a.decision, a.action_kind.as_deref()) {
                (DecisionKind::Action, Some(kind)) => format!("Action: {kind}"),
                (DecisionKind::Action, None) => "Action".into(),
                (DecisionKind::Skip, _) => "Skip".into(),
            },
            reason: super::reason::ReasonView::of(a.reason),
            outcome: super::engine::outcome_label(a.mode, a.outcome),
            outcome_word: a.outcome.as_str(),
            at: Stamp::new(now, a.last_seen_at),
        }
    }
}

/// Globs of each side an overlap row lists (a PR can reserve hundreds).
const OVERLAP_SHOWN: usize = 10;

/// Another live task whose reserved paths overlap this one's, in the Paths panel. The title
/// and the paths are agent-written: the template marks them as peer text.
pub struct OverlapRow {
    pub id: String,
    pub short_id: String,
    pub status: &'static str,
    pub project: ProjectLabel,
    pub title: String,
    pub owner: Option<String>,
    /// Its globs that overlap this task's.
    pub theirs: Vec<String>,
    /// This task's globs they overlap.
    pub mine: Vec<String>,
    /// Where their overlapping globs come from: "declared", "in PR #12" or both.
    pub source: String,
    /// Globs past `OVERLAP_SHOWN` left out of `theirs` and `mine`.
    pub theirs_more: usize,
    pub mine_more: usize,
}

/// Another live task whose branch changes the same files as this one's, from both
/// branches' changed hunks (`service::region_overlap`). The title and the paths are
/// agent-written: the template marks them as peer text.
pub struct RegionRow {
    pub id: String,
    pub short_id: String,
    pub status: &'static str,
    pub project: ProjectLabel,
    pub title: String,
    pub owner: Option<String>,
    /// The same region of some file: both threads got the order note.
    pub same_code: bool,
    /// Where they change the same code ("lines 12–40 of `src/x.rs`"), at most
    /// `OVERLAP_SHOWN`.
    pub places: Vec<String>,
    /// Files both change in different code, at most `OVERLAP_SHOWN`.
    pub files: Vec<String>,
    /// Entries past `OVERLAP_SHOWN` left out of `places` and `files`.
    pub more: usize,
}

/// One delegation (a subagent dispatched for this task) in the Delegations section.
/// `description` and `output` are agent-written: the template marks them as peer text.
pub struct DelegationRow {
    pub id: String,
    /// `active`, `quiet`, `done` or `lost`: shown as the chip's word, never colour alone.
    pub status: &'static str,
    pub by: String,
    pub description: String,
    pub kind: Option<String>,
    pub model: Option<String>,
    pub output: Option<String>,
    pub last_tool: Option<String>,
    pub started: Stamp,
    pub activity: Stamp,
    pub finished: Option<Stamp>,
}

#[derive(Deserialize, Default)]
pub struct TaskQuery {
    /// History cursor: show events older than this event id.
    #[serde(default)]
    pub before: Option<String>,
    /// Thread cursor: show messages sent before this message id.
    #[serde(default)]
    pub thread_before: Option<String>,
    /// Set when a decision named a plan that had been replaced.
    #[serde(default)]
    pub plan_changed: Option<String>,
    /// Set when a Stop on automatic approval came too late (`approved`) or found nothing
    /// pending (`none`).
    #[serde(default)]
    pub auto: Option<String>,
    /// Set after **Recheck now**.
    #[serde(default)]
    pub rechecked: Option<String>,
    /// Set after **Merge PR** succeeded.
    #[serde(default)]
    pub merged: Option<String>,
    /// Set after **Merge PR** added the PR to its base branch's merge queue.
    #[serde(default)]
    pub queued: Option<String>,
    /// Set when GitHub finished the background merge without merging or enqueuing.
    #[serde(default)]
    pub merge_failed: Option<String>,
    /// Set after **Merge PR** when GitHub accepted the request but has not finished it.
    #[serde(default)]
    pub merge_requested: Option<String>,
}

/// The Delivery panel's notice after an action redirected back, with its flash tone.
fn notice_of(q: &TaskQuery) -> Option<(&'static str, &'static str)> {
    if q.merged.is_some() {
        Some((
            "Merged on GitHub. The delivery engine records the Merged stage on its next pass.",
            "ok",
        ))
    } else if q.queued.is_some() {
        Some((
            "Added to the merge queue. GitHub merges the PR once the queue's checks pass; the \
             delivery engine records the Merged stage then.",
            "ok",
        ))
    } else if q.merge_requested.is_some() {
        Some((
            "Merge requested. GitHub is still processing it; this page updates when it's queued \
             or merged.",
            "ok",
        ))
    } else if q.merge_failed.is_some() {
        Some((
            "GitHub could not merge this PR. Open the pull request on GitHub to see why.",
            "warn",
        ))
    } else if q.rechecked.is_some() {
        Some((
            "Recheck requested: the delivery engine reads GitHub now.",
            "ok",
        ))
    } else {
        None
    }
}

fn lease_text(now: OffsetDateTime, task: &Task, owner: Option<&str>) -> String {
    let owner = owner.unwrap_or("nobody");
    match task.status {
        TaskStatus::Open => "Not claimed.".into(),
        TaskStatus::Backlog => "In the backlog: no agent starts it until you press Start.".into(),
        TaskStatus::Planning => match (task.plan_state, task.lease_expires_at) {
            (PlanState::Submitted, _) => format!(
                "Held by {owner} for planning; the lease does not expire while the plan awaits \
                 your approval."
            ),
            (_, Some(until)) if until > now => format!(
                "Held by {owner} for planning until {} (renewed by heartbeat).",
                Stamp::new(now, until).text
            ),
            (_, Some(until)) => format!(
                "Held by {owner} for planning, lease expired at {}; any eligible agent may take \
                 it over.",
                Stamp::new(now, until).text
            ),
            (_, None) => format!("Held by {owner} for planning."),
        },
        TaskStatus::Claimed => match task.lease_expires_at {
            Some(until) if until > now => format!(
                "Held by {owner} until {} (renewed by heartbeat).",
                Stamp::new(now, until).text
            ),
            Some(until) => format!(
                "Held by {owner}, lease expired at {}; any eligible agent may take it over.",
                Stamp::new(now, until).text
            ),
            None => format!("Held by {owner}."),
        },
        TaskStatus::Blocked | TaskStatus::Review => format!(
            "Held by {owner}; the lease does not expire while {}.",
            task.status
        ),
        TaskStatus::Delivering => {
            format!("Finished by {owner}; the lease does not expire while delivery is tracked.")
        }
        TaskStatus::Done => format!("Finished by {owner}."),
        TaskStatus::Requested => {
            "Asked of this project; waiting for the human to approve it.".into()
        }
        TaskStatus::Cancelled => "Cancelled.".into(),
    }
}

async fn event_view(
    labels: &mut Labels<'_>,
    now: OffsetDateTime,
    e: &TaskEvent,
) -> StoreResult<EventView> {
    let child = e
        .payload
        .as_ref()
        .and_then(|p| p.get("child_title"))
        .and_then(|t| t.as_str())
        .map(str::to_string);
    let note = match autonomy_note(labels, e).await? {
        Some(n) => Some(n),
        None => e.note.clone(),
    };
    Ok(EventView {
        kind: if e.kind == crate::domain::TaskEventKind::Backlogged
            && e.payload
                .as_ref()
                .and_then(|p| p.get("reason"))
                .and_then(|r| r.as_str())
                == Some("fruitless")
        {
            "parked by Axle: keeps being released".into()
        } else if let crate::domain::TaskEventKind::Unknown(raw) = e.kind {
            format!("Unknown event ({raw})")
        } else {
            e.kind.as_str().replace('_', " ")
        },
        actor: labels.task_event_actor_label(e).await?,
        at: Stamp::new(now, e.at),
        note,
        child,
        link: (e.kind == crate::domain::TaskEventKind::HandedOff)
            .then(|| e.payload.as_ref()?.get("handoff")?.as_str())
            .flatten()
            .filter(|id| id.parse::<crate::domain::HandoffId>().is_ok())
            .map(|id| (format!("/ui/handoffs/{id}"), "View handoff")),
    })
}

/// Why autonomy did what an event records, in words: a `routed` event autonomy made ("Routed
/// to `p/host/h` by autonomy (oldest open task)") and the block after K nudges ("Axle
/// blocked this task: no progress after 3 nudges"). `autonomy_nudged` events carry their own
/// note. `None` for every other event.
async fn autonomy_note(labels: &mut Labels<'_>, e: &TaskEvent) -> StoreResult<Option<String>> {
    let Some(p) = e.payload.as_ref() else {
        return Ok(None);
    };
    match e.kind {
        TaskEventKind::Routed => {
            let why = match p.get("autonomy").and_then(|a| a.as_str()) {
                Some("pickup") => "oldest open task",
                Some("chain") => "next after a finished task",
                _ => return Ok(None),
            };
            let to = match p
                .get("agent_id")
                .and_then(|a| a.as_str())
                .and_then(|a| a.parse::<crate::domain::AgentId>().ok())
            {
                Some(a) => format!(" to {}", labels.agent_label(a).await?),
                None => String::new(),
            };
            Ok(Some(format!("Routed{to} by autonomy ({why})")))
        }
        TaskEventKind::Blocked if p.get("by").and_then(|b| b.as_str()) == Some("autonomy") => {
            let n = p.get("nudges").and_then(|n| n.as_u64()).unwrap_or(0);
            Ok(Some(format!(
                "Axle blocked this task: no progress after {n} nudge{}",
                if n == 1 { "" } else { "s" }
            )))
        }
        _ => Ok(None),
    }
}

pub async fn task_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Path(id): Path<String>,
    Query(q): Query<TaskQuery>,
    headers: axum::http::HeaderMap,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> UiResult<Response> {
    let id: TaskId = id.parse().map_err(|_| UiError::NotFound("No such task."))?;
    let path = format!("/ui/tasks/{id}");
    if let Some(react) =
        super::react::page(&state, &session, &headers, &path, raw.as_deref(), "Task").await
    {
        return react;
    }
    render_task_page(&state, session, id, q, None).await
}

/// The task page, with `error` (a refused delivery action) shown in the Delivery panel.
pub(super) async fn render_task_page(
    state: &AppState,
    session: SessionCtx,
    id: TaskId,
    q: TaskQuery,
    error: Option<String>,
) -> UiResult<Response> {
    render_task_page_with(state, session, id, q, error, LinkForm::default()).await
}

/// The task page, with `error` in the Delivery panel and `link_form` (a refused link: its
/// reason and the values typed) in the Link a task form.
pub(super) async fn render_task_page_with(
    state: &AppState,
    session: SessionCtx,
    id: TaskId,
    q: TaskQuery,
    error: Option<String>,
    link_form: LinkForm,
) -> UiResult<Response> {
    let store = &*state.store;
    let task = store
        .get_task(id)
        .await?
        .ok_or(UiError::NotFound("No such task."))?;
    let before = match q.before.as_deref().filter(|b| !b.is_empty()) {
        Some(b) => Some(
            b.parse::<uuid::Uuid>()
                .map_err(|_| UiError::Invalid("Bad history cursor.".into()))?,
        ),
        None => None,
    };
    let now = state.clock.now();
    let mut labels = Labels::load(store).await?;

    let owner = match task.owner_agent_id {
        Some(a) => Some(labels.agent_label(a).await?),
        None => None,
    };
    let parent = match task.parent_id {
        Some(p) => store
            .get_task(p)
            .await?
            .map(|parent| (p.to_string(), parent.title)),
        None => None,
    };
    let eligibility = match (&task.eligibility.harness, &task.eligibility.host) {
        (None, None) => None,
        (harness, host) => Some(format!(
            "{} on {}",
            harness.as_deref().unwrap_or("any harness"),
            host.as_deref().unwrap_or("any host")
        )),
    };
    let extra = store.task_projects(id).await?;
    let (aspect, label) = state_mark(&task);
    let estimate_event = store
        .task_events_page(id, Some(TaskEventKind::EstimateRevised), None, 1)
        .await?
        .into_iter()
        .next();
    let estimate_rationale = match estimate_event {
        Some(event) => event
            .payload
            .as_ref()
            .and_then(|p| p.get("rationale").or_else(|| p.get("estimate_rationale")))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        None => store
            .task_events_page(id, Some(TaskEventKind::Created), None, 1)
            .await?
            .into_iter()
            .next()
            .and_then(|event| {
                event.payload.and_then(|p| {
                    p.get("estimate_rationale")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                })
            }),
    };
    let open = !matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled);
    // The usage summary also needs to know whether subtasks exist, so fetch the list once.
    let kids = store
        .list_tasks(&TaskFilter {
            parent: Some(id),
            ..TaskFilter::default()
        })
        .await?;
    let blocked = blocked_view(store, now, &task, owner.as_deref()).await?;
    let wake_reasons = state
        .wake
        .explain(Some(task.id), None, 10)
        .await?
        .into_iter()
        .map(|attempt| WakeReasonView {
            at: Stamp::new(now, attempt.at),
            trigger: attempt.trigger.as_str().into(),
            outcome: attempt.outcome.as_str().into(),
            reason: attempt
                .detail
                .unwrap_or_else(|| "no hold reason (sent)".into()),
        })
        .collect();
    let owner_handoff = match task.status {
        TaskStatus::Done | TaskStatus::Cancelled => None,
        _ => super::handoff::owner_handoff(state, &mut labels, &task, now).await?,
    };
    let limit_wait = if let Some(session) = task.owner_session_id {
        store
            .limit_waits_for_session(session)
            .await?
            .into_iter()
            .find(|wait| {
                wait.continue_at.is_some() && wait.cancelled_at.is_none() && wait.sent_at.is_none()
            })
            .map(|wait| LimitWaitView {
                id: wait.id,
                text: format_reset_local(
                    wait.continue_at.unwrap(),
                    state.clock.local_offset(wait.continue_at.unwrap()),
                ),
            })
    } else {
        None
    };
    let view = TaskView {
        id: task.id.to_string(),
        title: task.title.clone(),
        standing_job: store
            .list_task_standing_jobs(std::slice::from_ref(&task.id))
            .await?
            .into_iter()
            .next()
            .map(|j| {
                let href = format!("/ui/projects/{}/jobs#job-{}", j.project_id, j.job_id);
                (j.name, href)
            }),
        source_link: store
            .list_external_refs_for_task(task.id)
            .await?
            .into_iter()
            .find(|r| r.source == "github")
            .and_then(|r| {
                let url = reqwest::Url::parse(&r.canonical_url).ok()?;
                (url.scheme() == "https"
                    && url
                        .host_str()
                        .is_some_and(|host| host.eq_ignore_ascii_case(&r.host)))
                .then(|| url.to_string())
            }),
        status: task.status.as_str(),
        aspect,
        label,
        wake_reasons,
        expected_prs: task.expected_prs,
        requires_plan: task.requires_plan,
        plan_words: plan_words(task.plan_state),
        can_decide: task.status == TaskStatus::Planning && task.plan_state == PlanState::Submitted,
        also: extra.iter().map(|p| labels.project(*p)).collect(),
        can_add_project: task.parent_id.is_none() && open,
        can_move: task.parent_id.is_none() && extra.is_empty(),
        project: labels.project(task.project_id),
        created_by: labels.actor_label(task.created_by).await?,
        created_at: Stamp::new(now, task.created_at),
        parent,
        lease: lease_text(now, &task, owner.as_deref()),
        not_routed: crate::service::wake::current_not_routed(store, &task, now)
            .await?
            .and_then(|e| e.note),
        lease_bar: lease_view(now, state.config.lease_ttl, &task),
        owner,
        eligibility,
        can_release: matches!(
            task.status,
            TaskStatus::Planning
                | TaskStatus::Claimed
                | TaskStatus::Blocked
                | TaskStatus::Review
                | TaskStatus::Delivering
        ),
        can_cancel: !matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled),
        can_mark_done: crate::service::tasks::HUMAN_DONE_FROM.contains(&task.status),
        priority: task.priority.as_str(),
        size: crate::service::sizing::size_str(task.size),
        requirements: task
            .requirements
            .as_slice()
            .iter()
            .map(|id| id.as_str().to_owned())
            .collect(),
        estimate_rationale,
        can_set_priority: open,
        plan_only: task.plan_only,
        can_plan_this: task.status == TaskStatus::Backlog && task.plan_state != PlanState::Approved,
        starts: if task.status == TaskStatus::Backlog
            || (task.status == TaskStatus::Open
                && kids.iter().any(|k| k.status == TaskStatus::Backlog))
        {
            state.tasks.start_preview(id).await.map_err(|e| match e {
                crate::service::tasks::TaskError::Store(e) => UiError::from(e),
                _ => UiError::NotFound("No such task."),
            })?
        } else {
            (0, 0)
        },
        can_move_to_backlog: task.status == TaskStatus::Open
            || (task.status == TaskStatus::Planning && task.plan_only),
        docs: task.docs.clone(),
        usage: usage_line(state, id, task.project_id, !kids.is_empty()).await?,
        workspace: match store.task_workspace(id).await? {
            Some(w) => Some(WorkspaceView {
                unpushed: crate::service::stalls::unpushed_workspace(store, id, None)
                    .await?
                    .is_some(),
                host: w.host,
                path: w.path,
                branch: w.branch,
                source: if w.explicit {
                    "set with task_update"
                } else {
                    "reported by the session"
                },
                updated: Stamp::new(now, w.updated_at),
            }),
            None => None,
        },
    };

    // The newest page of the thread (one extra tells whether an earlier page exists),
    // shown oldest first.
    let thread_before = match q.thread_before.as_deref().filter(|b| !b.is_empty()) {
        Some(b) => Some(
            b.parse::<MessageId>()
                .map_err(|_| UiError::Invalid("Bad thread cursor.".into()))?,
        ),
        None => None,
    };
    let mut posts = store
        .task_thread_page(id, thread_before, THREAD_PER_PAGE + 1)
        .await?;
    let earlier = if posts.len() > THREAD_PER_PAGE as usize {
        posts.truncate(THREAD_PER_PAGE as usize);
        posts
            .last()
            .map(|m| format!("/ui/tasks/{id}?thread_before={}", m.id))
    } else {
        None
    };
    posts.reverse();
    let mut thread = Vec::with_capacity(posts.len());
    for m in &posts {
        thread.push(message_view(&mut labels, now, m).await?);
    }

    // One extra event tells whether an older page exists.
    let mut page = store
        .task_events_page(id, None, before, EVENTS_PER_PAGE + 1)
        .await?;
    let more = page.len() > EVENTS_PER_PAGE as usize;
    page.truncate(EVENTS_PER_PAGE as usize);
    let older = if more {
        page.last()
            .map(|e| format!("/ui/tasks/{id}?before={}", e.id))
    } else {
        None
    };
    // The human's events made through a paired device say which ("you, via Pixel").
    let devices: std::collections::HashMap<_, _> = if page.iter().any(|e| e.actor == Actor::Human) {
        store.human_event_devices(id).await?.into_iter().collect()
    } else {
        Default::default()
    };
    let mut events = Vec::with_capacity(page.len());
    for e in &page {
        let mut view = event_view(&mut labels, now, e).await?;
        if let Some(device) = devices.get(&e.id) {
            view.actor = format!("{}, via {device}", view.actor);
        }
        events.push(view);
    }

    let evidence = store
        .task_events_page(id, Some(TaskEventKind::Done), None, 1)
        .await?
        .into_iter()
        .next()
        .and_then(|e| e.payload)
        .map(|p| serde_json::from_value::<Evidence>(p).unwrap_or_default());

    // One query for every subtask's release; newest first, so the first row per task wins.
    let mut releases: HashMap<TaskId, super::signals::LinkChip> = HashMap::new();
    if !kids.is_empty() {
        for (_, row) in store.subtask_releases(&[id]).await? {
            if let Some(chip) = super::signals::stage_detail(&row) {
                releases.entry(row.task_id).or_insert(chip);
            }
        }
    }
    let open_children = kids
        .iter()
        .filter(|c| !matches!(c.status, TaskStatus::Done | TaskStatus::Cancelled))
        .count();
    // Its follow-ups: its children, or beside it under the parent put above it.
    let siblings = match task.parent_id {
        Some(p) => store.children_of(&[p]).await?,
        None => Vec::new(),
    };
    let mut followups = Vec::new();
    for c in kids.iter().chain(&siblings) {
        let Some((kind, number)) = crate::service::delivery::followup::followup_of(c) else {
            continue;
        };
        if !crate::service::delivery::followup::fixes(c, &task) {
            continue;
        }
        if matches!(c.status, TaskStatus::Done | TaskStatus::Cancelled) {
            continue;
        }
        let (state, who) = match c.owner_agent_id {
            Some(a) => (
                "claimed",
                format!("claimed by {}", labels.agent_label(a).await?),
            ),
            None => ("open", "open, not claimed yet".to_string()),
        };
        followups.push(FollowupLine {
            href: format!("/ui/tasks/{}", c.id),
            text: format!("Follow-up on PR #{number} ({}): {who}", kind.label()),
            state,
        });
    }
    let mut children = Vec::with_capacity(kids.len());
    for c in kids {
        let owner = match c.owner_agent_id {
            Some(a) => Some(labels.agent_label(a).await?),
            None => None,
        };
        children.push(ChildLink {
            id: c.id.to_string(),
            status: c.status.as_str(),
            project: labels.project(c.project_id),
            release: releases.remove(&c.id),
            title: c.title,
            owner,
        });
    }

    let related = state
        .tasks
        .related(id)
        .await
        .map_err(|e| match e {
            crate::service::tasks::TaskError::Store(e) => UiError::from(e),
            e => UiError::Invalid(e.to_string()),
        })?
        .into_iter()
        // `blocked-by` links have lists of their own.
        .filter(|r| r.link.kind != crate::domain::LinkKind::BlockedBy)
        .map(|r| RelatedLink {
            id: r.other.id.to_string(),
            label: r.label(),
            kind: r.link.kind.as_str(),
            status: r.other.status.as_str(),
            project: labels.project(r.other.project_id),
            title: r.other.title,
        })
        .collect();

    let deps = state.tasks.dependencies(id).await.map_err(|e| match e {
        crate::service::tasks::TaskError::Store(e) => UiError::from(e),
        e => UiError::Invalid(e.to_string()),
    })?;
    let dependency = |d: crate::service::tasks::Dependency,
                      state: &'static str,
                      label: String,
                      labels: &Labels<'_>| DependencyLink {
        release: d
            .blocker_release
            .as_ref()
            .and_then(super::signals::stage_detail)
            .map(|c| super::signals::LinkChip {
                text: format!("released {}", c.text),
                ..c
            }),
        until: d.until.as_str(),
        id: d.other.id.to_string(),
        short_id: crate::domain::short_id(d.other.id),
        status: d.other.status.as_str(),
        project: labels.project(d.other.project_id),
        title: d.other.title,
        state,
        label,
    };
    let blocked_by: Vec<DependencyLink> = deps
        .blocked_by
        .into_iter()
        .map(|d| {
            let st = dependency_state(&d.other, d.satisfied, d.blocker_stage);
            let label = dependency_label(&d.other, &d);
            dependency(d, st, label, &labels)
        })
        .collect();
    let blocks: Vec<DependencyLink> = deps
        .blocks
        .into_iter()
        .map(|d| {
            let st = dependency_state(&task, d.satisfied, d.blocker_stage);
            let label = dependency_label(&task, &d);
            dependency(d, st, label, &labels)
        })
        .collect();
    let dependencies: Vec<DependencyGroup> = [
        DependencyGroup {
            label: "Blocked by",
            key: "blocked-by",
            tip: "Nobody can claim this task until each one here is done, cancelled or at the \
                  stage its link waits for",
            links: blocked_by,
        },
        DependencyGroup {
            label: "Blocks",
            key: "blocks",
            tip: "Each one here waits until this task is done, cancelled or at the stage its \
                  link waits for",
            links: blocks,
        },
    ]
    .into_iter()
    .filter(|g| !g.links.is_empty())
    .collect();

    let reserved = state.tasks.reservations(&task).await.map_err(|e| match e {
        crate::service::tasks::TaskError::Store(e) => UiError::from(e),
        e => UiError::Invalid(e.to_string()),
    })?;
    let pr_paths_cut = reserved.pr_paths.len() >= crate::store::MAX_PR_FILES;
    let mut overlaps = Vec::with_capacity(reserved.overlaps.len());
    for o in reserved.overlaps {
        let owner = match o.task.owner_agent_id {
            Some(a) => Some(labels.agent_label(a).await?),
            None => None,
        };
        let source = o.source_label();
        overlaps.push(OverlapRow {
            id: o.task.id.to_string(),
            short_id: crate::domain::short_id(o.task.id),
            status: o.task.status.as_str(),
            project: labels.project(o.task.project_id),
            title: o.task.title,
            owner,
            source,
            theirs_more: o.theirs.len().saturating_sub(OVERLAP_SHOWN),
            mine_more: o.mine.len().saturating_sub(OVERLAP_SHOWN),
            theirs: o.theirs.into_iter().take(OVERLAP_SHOWN).collect(),
            mine: o.mine.into_iter().take(OVERLAP_SHOWN).collect(),
        });
    }

    let mut regions = Vec::new();
    for s in crate::service::region_overlap::of_task(&*state.store, &task).await? {
        let o = s.overlap;
        let Some(t) = state.store.get_task(s.other).await? else {
            continue;
        };
        let owner = match t.owner_agent_id {
            Some(a) => Some(labels.agent_label(a).await?),
            None => None,
        };
        let more = (o.same_region.len() + o.same_file.len()).saturating_sub(OVERLAP_SHOWN);
        regions.push(RegionRow {
            id: t.id.to_string(),
            short_id: crate::domain::short_id(t.id),
            status: t.status.as_str(),
            project: labels.project(t.project_id),
            title: t.title,
            owner,
            same_code: !o.same_region.is_empty(),
            places: o
                .same_region
                .iter()
                .take(OVERLAP_SHOWN)
                .map(|r| r.describe())
                .collect(),
            files: o
                .same_file
                .into_iter()
                .take(OVERLAP_SHOWN.saturating_sub(o.same_region.len()))
                .collect(),
            more,
        });
    }

    let mut delegations = Vec::new();
    let rows = state
        .store
        .list_delegations(
            &crate::store::DelegationQuery {
                task: Some(id),
                ..Default::default()
            },
            now,
        )
        .await?;
    // Newest first, like the thread's latest messages.
    for d in rows.into_iter().rev() {
        delegations.push(DelegationRow {
            id: d.id.to_string(),
            status: d.status.as_str(),
            by: labels.agent_label(d.agent_id).await?,
            description: d.description,
            kind: d.subagent_type,
            model: d.model,
            output: d.output_path,
            last_tool: d.last_tool,
            started: Stamp::new(now, d.created_at),
            activity: Stamp::new(now, d.last_activity_at),
            finished: d.finished_at.map(|f| Stamp::new(now, f)),
        });
    }

    let plan = match crate::service::task_page::latest_plan(&*state.store, id).await? {
        Some(m) => {
            let submitted = state
                .store
                .latest_task_events(&[id], TaskEventKind::PlanSubmitted)
                .await?;
            Some(PlanView {
                model: super::needs::plan_model_words(submitted.first(), &m),
                specs: crate::service::specs::of_plan(submitted.first(), m.id),
                order: crate::service::rank::preview_of(
                    &*state.store,
                    task.project_id,
                    submitted.first(),
                    m.id,
                )
                .await?,
                id: m.id.to_string(),
                from: labels.actor_label(m.from).await?,
                at: Stamp::new(now, m.created_at),
                body: m.body,
                options: m.options,
            })
        }
        None => None,
    };
    let plan_auto = match &plan {
        Some(_)
            if task.status == TaskStatus::Planning && task.plan_state == PlanState::Submitted =>
        {
            super::plan_auto::chips(&*state.store, &[id], now)
                .await?
                .remove(&id)
        }
        _ => None,
    };
    // A task whose holder ever proposed a spec change reads its history: the approved specs
    // follow an approved change, and a pending one is shown to decide.
    let history = if plan.is_some()
        && !store
            .latest_task_events(&[id], TaskEventKind::SpecChangeProposed)
            .await?
            .is_empty()
    {
        Some(store.task_events(id).await?)
    } else {
        None
    };
    let spec_change = history
        .as_deref()
        .filter(|_| task.status == TaskStatus::Claimed)
        .and_then(super::needs::spec_change_view);
    let specs = if plan.is_some() {
        let approval = store
            .task_events_page(id, Some(TaskEventKind::PlanApproved), None, 1)
            .await?
            .into_iter()
            .next();
        let submitted = match approval.as_ref() {
            Some(approval) => store
                .task_events_page(id, Some(TaskEventKind::PlanSubmitted), Some(approval.id), 1)
                .await?
                .into_iter()
                .next(),
            None => None,
        };
        let approved = match history.as_deref() {
            Some(h) => crate::service::specs::approved(h).map(crate::service::specs::of),
            None => submitted.as_ref().map(crate::service::specs::of),
        }
        .unwrap_or_default();
        if approved.is_empty() {
            None
        } else {
            let pr_head = store
                .task_pr(id)
                .await?
                .filter(|pr| pr.state == crate::domain::PrState::Open)
                .and_then(|pr| pr.head_sha);
            let mut before = None;
            let check = loop {
                const CHECK_PAGE_SIZE: u32 = 32;
                let page = store
                    .task_events_page(id, Some(TaskEventKind::Checked), before, CHECK_PAGE_SIZE)
                    .await?;
                let next_before = page.last().map(|event| event.id);
                let page_len = page.len();
                if let Some(clean) = page.into_iter().find(|event| {
                    event.payload.as_ref().is_some_and(|p| {
                        p.get("dirty").and_then(serde_json::Value::as_bool) != Some(true)
                    })
                }) {
                    break Some(clean);
                }
                if page_len < CHECK_PAGE_SIZE as usize {
                    break None;
                }
                before = next_before;
            };
            let check = match pr_head.as_deref() {
                Some(head) => store.latest_check(id, head).await?,
                None => check,
            };
            let statuses = check
                .as_ref()
                .map(|event| crate::service::specs::outcomes(&approved, &short_id(id), Some(event)))
                .unwrap_or_else(|| {
                    approved
                        .iter()
                        .map(|spec| (spec.name.clone(), crate::service::specs::Status::Unreported))
                        .collect()
                });
            let display_head = pr_head.clone().or_else(|| {
                check.as_ref().and_then(|event| {
                    event
                        .payload
                        .as_ref()?
                        .get("head")?
                        .as_str()
                        .map(str::to_owned)
                })
            });
            let pending =
                if crate::service::settings::effective_or_defaults(store, Some(task.project_id))
                    .await
                    .auto_complete()
                {
                    pr_head.as_deref().and_then(|head| {
                        crate::service::specs::pending_with_reason(
                            &statuses,
                            &short_id(id),
                            head,
                            check.as_ref(),
                        )
                    })
                } else {
                    None
                };
            let at = check.as_ref().map(|event| Stamp::new(now, event.at));
            Some(SpecsView {
                pending,
                rows: approved
                    .into_iter()
                    .map(|spec| {
                        let status = statuses
                            .iter()
                            .find(|(name, _)| name == &spec.name)
                            .map(|(_, s)| s.as_str())
                            .unwrap_or("unreported");
                        SpecResultView {
                            spec,
                            status,
                            head: display_head.clone(),
                            at: at.as_ref().map(|stamp| Stamp {
                                text: stamp.text.clone(),
                                iso: stamp.iso.clone(),
                                ago: stamp.ago.clone(),
                            }),
                        }
                    })
                    .collect(),
            })
        }
    } else {
        None
    };
    let mut addable = project_options(&labels, None);
    addable.retain(|p| {
        p.id != task.project_id.to_string() && !extra.iter().any(|e| e.to_string() == p.id)
    });

    // A subtask lives in the task's project or one of its extra projects.
    let mut allowed = vec![task.project_id];
    allowed.extend(extra.iter().copied());
    let child_projects: Vec<ProjectOption> = allowed
        .into_iter()
        .map(|p| {
            let label = labels.project(p);
            ProjectOption {
                id: p.to_string(),
                name: label.name,
                key: label.key,
                line: label.line,
                selected: p == task.project_id,
            }
        })
        .collect();

    // The live refresh re-renders the page being viewed, not the newest one.
    let cursors: Vec<String> = [
        thread_before.map(|m| format!("thread_before={m}")),
        before.map(|e| format!("before={e}")),
    ]
    .into_iter()
    .flatten()
    .collect();
    let refresh = if cursors.is_empty() {
        format!("/ui/tasks/{id}")
    } else {
        format!("/ui/tasks/{id}?{}", cursors.join("&"))
    };

    let actions = state
        .store
        .latest_engine_actions_for_task(task.id.as_uuid())
        .await?;
    let auto_merge = super::auto_merge::panel(state, &task, &actions).await?;
    let owner_merge = if task.status == TaskStatus::Delivering {
        state
            .delivery
            .merge_status(state.merger.as_deref(), task.id)
            .await
            .map_err(|e| UiError::Internal(e.to_string()))?
            .filter(|s| {
                use crate::service::delivery::owner_merge::MergeState;
                matches!(s.state, MergeState::Merging | MergeState::Stopped)
            })
    } else {
        None
    };
    let engine = actions
        .into_iter()
        .map(|a| EngineDecisionRow::of(now, &state.engine_rules, a))
        .collect();
    // The task pickers search the server; they start with nothing chosen (or, after a
    // refused link, the task that was chosen).
    let link_targets = super::options::task_choices(state, &labels, &link_form.task).await?;
    let parent_targets = super::options::task_choices(state, &labels, "").await?;
    let fleet = super::fleet::task_panel(state, &mut labels, &task).await?;
    let shell = Shell::load(state, &session, Nav::Board).await?;
    // The project pickers' Recent group: the top bar's ranking.
    let recent = super::views::recent_projects(state, &shell, labels.projects.values()).await?;
    html(&TaskPage {
        checks: super::checks::panel(state, &task, now).await?,
        engine,
        auto_merge,
        owner_merge,
        fleet,
        delivery: DeliveryPanel {
            followups,
            ..delivery_panel(state, &task, now, error, notice_of(&q)).await?
        },
        refresh,
        shell,
        composer: Composer::new(
            "task-post-body",
            format!("/ui/tasks/{}/post", task.id),
            session.csrf.clone(),
            "Message",
            "Post as you",
        )
        .with_importance(),
        blocked_composer: blocked
            .as_ref()
            .filter(|b| b.waiting_kind == "human")
            .map(|_| {
                Composer::new(
                    "blocked-reply",
                    format!("/ui/tasks/{}/post", task.id),
                    session.csrf.clone(),
                    "Answer in the thread",
                    "Send to the agent",
                )
                .hidden("importance", "high")
            }),
        owner_handoff,
        limit_wait,
        chat_with: task.owner_agent_id.map(|a| a.to_string()),
        task: view,
        extension_links: crate::service::registry::approved_links(store, task.project_id.as_uuid())
            .await?
            .into_iter()
            .filter_map(|entry| {
                let label = entry.description.trim().to_owned();
                Some(ExtensionTaskLink {
                    label: if label.is_empty() { entry.name } else { label },
                    href: entry.source?,
                })
            })
            .collect(),
        thread,
        events,
        older,
        paged: before.is_some(),
        earlier,
        thread_paged: thread_before.is_some(),
        children,
        open_children,
        related,
        dependencies,
        link_form,
        paths: reserved.declared,
        pr_paths: reserved.pr_paths,
        pr_paths_pr: reserved.pr,
        pr_paths_cut,
        overlaps,
        regions,
        delegations,
        findings: super::knowledge::for_task(&*state.store, task.project_id, task.id).await?,
        evidence,
        child_picker: picker_over(
            ProjectPicker::new("child-project", "project", "Project")
                .restricted()
                .recent(recent.clone()),
            &child_projects,
        ),
        add_project_picker: picker_over(
            ProjectPicker::new("add-project", "project", "Add a project")
                .restricted()
                .recent(recent),
            &addable,
        ),
        link_targets,
        parent_targets,
        task_src: super::options::task_src(id),
        can_wake: wakeable(&task),
        plan,
        specs,
        spec_change,
        plan_changed: q.plan_changed.is_some(),
        plan_auto,
        auto_outcome: match q.auto.as_deref() {
            Some("approved") => {
                Some("Axle had already approved this plan automatically before your Stop arrived.")
            }
            Some(_) => Some("No automatic approval was pending for this plan."),
            None => None,
        },
        blocked,
        addable,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn preview_flattens_and_cuts() {
        assert_eq!(preview("a\n\n b"), "a b");
        let long = "x".repeat(200);
        let p = preview(&long);
        assert_eq!(p.chars().count(), 141);
        assert!(p.ends_with('…'));
    }

    #[test]
    fn stamps_read_in_utc() {
        let now = datetime!(2026-11-27 9:05 UTC);
        let s = Stamp::new(now, datetime!(2026-11-27 9:00 UTC));
        assert_eq!(s.text, "2026-11-27 09:00 UTC");
        assert_eq!(s.ago, "5m ago");
        assert!(s.iso.starts_with("2026-11-27T09:00:00"));
    }
}

/// The server-rendered confirm step of **Mark done** on a task with open subtasks: lists them
/// and offers marking only the task done, or the task and all of them.
#[derive(Template)]
#[template(path = "mark_done.html")]
struct MarkDonePage {
    shell: Shell,
    id: String,
    title: String,
    project: ProjectLabel,
    /// The note typed on the task page, carried to either choice.
    note: String,
    /// The open tasks below it, parents before their children.
    open: Vec<ChildLink>,
}

pub(super) async fn render_mark_done_confirm(
    state: &AppState,
    session: SessionCtx,
    task: &Task,
    open: Vec<Task>,
    note: String,
) -> UiResult<Response> {
    let store = &*state.store;
    let mut labels = Labels::load(store).await?;
    let mut rows = Vec::with_capacity(open.len());
    for c in open {
        let owner = match c.owner_agent_id {
            Some(a) => Some(labels.agent_label(a).await?),
            None => None,
        };
        rows.push(ChildLink {
            id: c.id.to_string(),
            status: c.status.as_str(),
            project: labels.project(c.project_id),
            release: None,
            title: c.title,
            owner,
        });
    }
    html(&MarkDonePage {
        shell: Shell::load(state, &session, Nav::Board).await?,
        id: task.id.to_string(),
        title: task.title.clone(),
        project: labels.project(task.project_id),
        note,
        open: rows,
    })
}
