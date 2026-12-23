//! `delegation_list` and `delegation_get` (read-only): the subagents sessions dispatched, as
//! `axl hook` recorded them. Everything the dispatching agent wrote (description, brief,
//! output path) comes back framed as its words; the labels it chose (type, model, isolation,
//! tool) are defused.

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{AxleMcp, Labels, ToolError, fragment, timestamp};
use crate::domain::{Actor, DelegationId, SessionId, TaskId};
use crate::service::identity::Resolved;
use crate::store::{Delegation, DelegationQuery};

/// Delegations listed when no `limit` is given, and the most one call returns.
const LIST_DEFAULT: u32 = 20;
const LIST_MAX: u32 = 100;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DelegationListParams {
    /// Only delegations linked to this task (any agent's).
    pub task: Option<String>,
    /// Only delegations dispatched by this session.
    pub session: Option<String>,
    /// The newest this many (default 20, at most 100).
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DelegationIdParams {
    /// Delegation id.
    pub id: String,
}

type ToolResult = Result<Value, ToolError>;

fn parse<T: std::str::FromStr>(what: &str, s: &str) -> Result<T, ToolError> {
    s.trim()
        .parse()
        .map_err(|_| ToolError::invalid(format!("{what} id {s:?} is not a valid id")))
}

/// A delegation as the tools show it; `brief` adds the framed brief.
async fn view(labels: &mut Labels<'_>, d: &Delegation, brief: bool) -> ToolResult {
    let by = Actor::Agent(d.agent_id, d.session_id);
    let description = labels.wrap(by, d.project_id, &d.description).await?;
    let output_path = match &d.output_path {
        Some(p) => Some(labels.wrap(by, d.project_id, p).await?),
        None => None,
    };
    // Agent-reported words (a type, a model, a tool name): one line, defused, not framed.
    let word = |s: &Option<String>| {
        s.as_deref()
            .map(|s| fragment(s, crate::service::delegations::LABEL_MAX))
    };
    let mut v = json!({
        "id": d.id,
        "status": d.status,
        "task": d.task_id,
        "session": d.session_id,
        "by": labels.agent(d.agent_id).await?,
        "description": description,
        "subagent_type": word(&d.subagent_type),
        "model": word(&d.model),
        "isolation": word(&d.isolation),
        "harness_agent_id": word(&d.harness_agent_id),
        "output_path": output_path,
        "created_at": timestamp(d.created_at),
        "last_activity_at": timestamp(d.last_activity_at),
        "last_tool": word(&d.last_tool),
        "finished_at": d.finished_at.map(timestamp),
    });
    if brief {
        v["brief"] = json!(labels.wrap(by, d.project_id, &d.brief).await?);
    }
    Ok(v)
}

impl AxleMcp {
    pub(super) async fn delegation_list_impl(
        &self,
        me: &Resolved,
        p: DelegationListParams,
    ) -> ToolResult {
        let task: Option<TaskId> = p.task.as_deref().map(|t| parse("task", t)).transpose()?;
        let session: Option<SessionId> = p
            .session
            .as_deref()
            .map(|s| parse("session", s))
            .transpose()?;
        let limit = p.limit.unwrap_or(LIST_DEFAULT).clamp(1, LIST_MAX);
        // Without a task or session filter: the caller's own agent's delegations.
        let agent = (task.is_none() && session.is_none()).then_some(me.agent.id);
        let rows = self
            .state
            .store
            .list_delegations(
                &DelegationQuery {
                    task,
                    session,
                    agent,
                    newest: Some(limit),
                },
                self.state.clock.now(),
            )
            .await?;
        let mut labels = Labels::new(&*self.state.store);
        let mut out = Vec::with_capacity(rows.len());
        // Newest first, the order a model reads a list in.
        for d in rows.iter().rev() {
            out.push(view(&mut labels, d, false).await?);
        }
        Ok(json!({ "delegations": out }))
    }

    pub(super) async fn delegation_get_impl(&self, p: DelegationIdParams) -> ToolResult {
        let id: DelegationId = parse("delegation", &p.id)?;
        let d = self
            .state
            .store
            .get_delegation(id, self.state.clock.now())
            .await?
            .ok_or_else(|| ToolError::invalid("delegation not found"))?;
        let mut labels = Labels::new(&*self.state.store);
        view(&mut labels, &d, true).await
    }
}
