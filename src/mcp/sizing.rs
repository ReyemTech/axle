//! Task sizing and agent fit on the MCP surface (spec
//! `docs/superpowers/specs/task-sizing-and-routing.md`, stage 4): the `capability_profile`
//! tool, the estimate fields of `task_create` / `task_update`, the fit of the tasks
//! `fetch_inbox` offers and the estimate history `task_get` shows. Every rule (validation,
//! who may revise or declare, the requirement gate, the fit order) is the service's
//! (`service::sizing`); this module adapts inputs and outputs. The profile is always the
//! caller's own: identity comes from the session, never from an argument.

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{AxleMcp, Labels, ToolError, timestamp};
use crate::domain::{ProjectId, Task, TaskEvent, TaskEventKind, TaskId, short_id};
use crate::service::identity::Resolved;
use crate::service::sizing::{
    FitExplanation, FitView, NewEstimate, ProfileEntryInput, SizingError, SizingService,
    check_rationale, parse_requirements, parse_size,
};
use crate::service::tasks::Caller;
use crate::store::{CapabilityProfile, TaskSize};

/// One declared capability.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct CapabilityEntryParam {
    /// Capability identifier: 1-64 characters of a-z, 0-9, `.`, `_` or `-` (e.g. `rust`,
    /// `postgres`, `gh-cli`).
    pub capability: String,
    /// `capable`, `incapable` (tasks requiring it are refused to you) or `unknown`.
    pub state: String,
    /// Optional evidence, at most 500 characters. Private: only you and the human see it;
    /// fit explanations never include it.
    pub note: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CapabilityProfileParams {
    /// Replace your whole declared profile with these entries (at most 64; `[]` clears it).
    /// Left out, the profile is only read.
    pub capabilities: Option<Vec<CapabilityEntryParam>>,
}

type ToolResult = Result<Value, ToolError>;

impl From<SizingError> for ToolError {
    fn from(e: SizingError) -> Self {
        match e {
            SizingError::Store(e) => e.into(),
            e => Self::Invalid(e.to_string()),
        }
    }
}

/// A new task's estimate from `task_create`'s optional fields, validated by the service
/// (`NewEstimate::check` runs again when the task is created).
pub(super) fn new_estimate(
    size: Option<&str>,
    rationale: Option<String>,
    requirements: Option<Vec<String>>,
) -> Result<NewEstimate, ToolError> {
    let estimate = NewEstimate {
        size: size.map(parse_size).transpose()?,
        rationale,
        requirements: requirements.unwrap_or_default(),
    };
    Ok(estimate.check()?)
}

/// What `task_update` changes about a task's estimate and requirements, parsed before any
/// write so invalid input changes nothing.
#[derive(Debug, Default)]
pub(super) struct SizingUpdate {
    revise: Option<(TaskSize, String)>,
    requirements: Option<Vec<String>>,
}

impl SizingUpdate {
    pub(super) fn parse(
        size: Option<&str>,
        rationale: Option<&str>,
        requirements: Option<Vec<String>>,
    ) -> Result<Self, ToolError> {
        let revise = match (size, rationale) {
            (Some(size), rationale) => Some((
                parse_size(size)?,
                check_rationale(rationale.unwrap_or_default())?,
            )),
            (None, Some(_)) => {
                return Err(ToolError::invalid(
                    "`estimate_rationale` goes with `size`: it explains the new estimate",
                ));
            }
            (None, None) => None,
        };
        if let Some(raw) = &requirements {
            parse_requirements(raw)?;
        }
        Ok(Self {
            revise,
            requirements,
        })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.revise.is_none() && self.requirements.is_none()
    }
}

/// A fit explanation: the category, a one-line summary and the requirement identifiers by
/// declared state. Built from identifiers and states only, never a profile note.
pub fn fit_json(e: &FitExplanation) -> Value {
    json!({
        "category": e.category.as_str(),
        "summary": e.summary(),
        "matched": e.matched,
        "unknown": e.unknown,
        "incapable": e.incapable,
    })
}

/// A whole declared profile, notes included: only ever returned to the agent itself (or
/// the human).
pub fn profile_json(profile: &CapabilityProfile) -> Value {
    let entries: Vec<Value> = profile
        .0
        .iter()
        .map(|(id, entry)| {
            json!({
                "capability": id,
                "state": entry.state.as_str(),
                "note": entry.note,
            })
        })
        .collect();
    json!(entries)
}

/// How a surface lets its caller see what a fit view left out.
pub struct NoteHints<'a> {
    /// Lists lower-fit tasks (`show_all: true`, `?show_all=true`).
    pub show_all: &'a str,
    /// Raises the limit (`available_limit`, `?limit=`).
    pub more: &'a str,
    /// The most that limit allows.
    pub max: usize,
    /// What lists every task of the project once the limit is at `max` (unranked, paged).
    pub beyond: &'a str,
}

/// The note a fit view carries when it left claimable tasks out: lower-fit ones the ordinary
/// (not show-all) view hides, and ones past the limit. Raising the limit is suggested only
/// below its maximum; at the maximum the note points to `hints.beyond` instead.
pub fn hidden_note(view: &FitView, hints: &NoteHints<'_>) -> Option<String> {
    let mut parts = Vec::new();
    if view.hidden_unknown > 0 {
        parts.push(format!(
            "{} more claimable task(s) have requirements your capability profile does not \
             declare (unknown fit) and are not shown yet; pass `{}` to list them.",
            view.hidden_unknown, hints.show_all
        ));
    }
    let cut = view.listed.saturating_sub(view.tasks.len());
    if cut > 0 {
        parts.push(if view.tasks.len() >= hints.max {
            format!(
                "{cut} more claimable task(s) are past the limit, which is at its maximum \
                 ({}); {} lists every task, unranked: candidates are `open`, or `claimed` / \
                 `planning` with `lease_expires_at` in the past, and a claim still checks \
                 eligibility, blockers and capability requirements.",
                hints.max, hints.beyond
            )
        } else {
            format!(
                "{cut} more claimable task(s) are past the limit; raise `{}` (at most {}) to \
                 list them.",
                hints.more, hints.max
            )
        });
    }
    if parts.is_empty() {
        return None;
    }
    parts.push("Fit is advisory: you may claim any of them.".to_owned());
    Some(parts.join(" "))
}

impl AxleMcp {
    pub(super) fn sizing(&self) -> SizingService {
        self.state.sizing()
    }

    pub(super) async fn capability_profile_impl(
        &self,
        me: &Resolved,
        p: CapabilityProfileParams,
    ) -> ToolResult {
        let sizing = self.sizing();
        let by = Caller::Agent(me);
        let (profile, updated) = match p.capabilities {
            Some(entries) => {
                let entries: Vec<ProfileEntryInput> = entries
                    .into_iter()
                    .map(|e| ProfileEntryInput {
                        capability: e.capability,
                        state: e.state,
                        note: e.note,
                    })
                    .collect();
                (sizing.set_profile(by, me.agent.id, &entries).await?, true)
            }
            None => (sizing.profile(by, me.agent.id).await?, false),
        };
        Ok(json!({
            "agent": Labels::new(&*self.state.store).agent(me.agent.id).await?,
            "capabilities": profile_json(&profile),
            "updated": updated,
        }))
    }

    /// `task_update`'s estimate revision and/or requirements change, refused before any write
    /// when the call also asks for another change (`other_changes`): each is its own call,
    /// so a refused part never leaves another written. The service checks who may.
    pub(super) async fn sizing_update(
        &self,
        me: &Resolved,
        id: TaskId,
        update: SizingUpdate,
        other_changes: bool,
    ) -> ToolResult {
        if other_changes {
            return Err(ToolError::invalid(
                "`size`, `estimate_rationale` and `requirements` go in a task_update of their \
                 own: send the other changes in a separate call",
            ));
        }
        let sizing = self.sizing();
        let mut task = None;
        if let Some((size, rationale)) = &update.revise {
            task = Some(
                sizing
                    .revise_estimate(Caller::Agent(me), id, *size, rationale)
                    .await?,
            );
        }
        if let Some(requirements) = &update.requirements {
            task = Some(
                sizing
                    .set_requirements(Caller::Agent(me), id, requirements)
                    .await?,
            );
        }
        let task = task.expect("a sizing update changes something");
        let mut labels = Labels::new(&*self.state.store);
        let mut v = labels.task_summary(&task).await?;
        let view = self.state.delivery.view(&task).await?;
        super::tools::delivery_fields(&mut v, &task, view);
        Ok(v)
    }

    /// `fetch_inbox`'s `available_tasks`, in fit order for the caller (`SizingService::
    /// recommend`), each with its `fit`; the total of claimable tasks; and the note on
    /// lower-fit tasks the ordinary view left out.
    pub(super) async fn available_tasks(
        &self,
        labels: &mut Labels<'_>,
        me: &Resolved,
        home: ProjectId,
        limit: usize,
        show_all: bool,
    ) -> Result<(Vec<Value>, usize, Option<String>), ToolError> {
        let view = self.sizing().recommend(me, home, limit, show_all).await?;
        let mut tasks = Vec::with_capacity(view.tasks.len());
        for r in &view.tasks {
            let t = &r.task;
            let mut summary = json!({
                "id": t.id,
                "short_id": short_id(t.id),
                "title": labels.task_title(t).await?,
                "created_at": timestamp(t.created_at),
                "requires_plan": t.requires_plan,
                "parent": t.parent_id,
                "priority": t.priority,
                "size": t.size,
                "requirements": t.requirements,
                "fit": fit_json(&r.explanation),
            });
            if let Some(total) = t.expected_prs {
                summary["expected_prs"] = json!(total);
            }
            tasks.push(summary);
        }
        let total = view.listed + view.hidden_unknown;
        Ok((
            tasks,
            total,
            hidden_note(
                &view,
                &NoteHints {
                    show_all: "show_all: true",
                    more: "available_limit",
                    max: super::tools::AVAILABLE_MAX,
                    beyond: "`task_list` for your project without `status`, paged with `after`/`next`,",
                },
            ),
        ))
    }

    /// The fit of `task` for the caller, for a claim's response.
    pub(super) async fn claimed_fit(&self, me: &Resolved, task: &Task) -> Value {
        let view = self
            .sizing()
            .rank_for(me.agent.id, vec![task.clone()], true)
            .await;
        view.tasks
            .first()
            .map_or(Value::Null, |r| fit_json(&r.explanation))
    }

    /// Why a claim of `id` was refused as not eligible: the requirements the caller's
    /// profile declares incapable, when that is the reason, else the other gates.
    pub(super) async fn not_eligible(&self, me: &Resolved, id: TaskId) -> ToolError {
        let unmet = match self.sizing().unmet_requirements(me.agent.id, id).await {
            Ok(unmet) => unmet,
            Err(e) => return e.into(),
        };
        if unmet.is_empty() {
            return ToolError::invalid(
                "you are not eligible for this task (harness, host or project)",
            );
        }
        let ids: Vec<&str> = unmet.iter().map(|c| c.as_str()).collect();
        ToolError::invalid(format!(
            "you are not eligible for this task: it requires {}, which your capability \
             profile declares incapable (see capability_profile)",
            ids.join(", ")
        ))
    }
}

/// A task's estimate history for `task_get`, oldest first: the creator's estimate (from the
/// `created` event, when it recorded one) and every revision, with who made it, when, and
/// the rationale framed as its author's words.
pub(super) async fn estimate_history(
    labels: &mut Labels<'_>,
    task: &Task,
    events: &[TaskEvent],
) -> Result<Vec<Value>, ToolError> {
    let project = Some(task.project_id);
    let mut out = Vec::new();
    for e in events {
        let payload = e.payload.as_ref();
        let field = |k: &str| payload.and_then(|p| p.get(k)).cloned();
        let (previous, size, rationale, source) = match e.kind {
            TaskEventKind::Created => match field("size") {
                Some(size) => (
                    Value::Null,
                    size,
                    field("estimate_rationale").and_then(|r| r.as_str().map(str::to_owned)),
                    field("estimate_source").unwrap_or(Value::Null),
                ),
                None => continue,
            },
            TaskEventKind::EstimateRevised => (
                field("previous_size").unwrap_or(Value::Null),
                field("size").unwrap_or(Value::Null),
                e.note.clone(),
                json!("revision"),
            ),
            _ => continue,
        };
        let rationale = match rationale {
            Some(text) => json!(labels.wrap(e.actor, project, &text).await?),
            None => Value::Null,
        };
        out.push(json!({
            "at": timestamp(e.at),
            "by": labels.actor(e.actor).await?,
            "source": source,
            "previous_size": previous,
            "size": size,
            "rationale": rationale,
        }));
    }
    Ok(out)
}
