//! `run_context` (read-only): what a fleet run did, for the agent that picks its task up
//! (fleets spec §10). Runs are scope data like tasks: any agent in the scope may read one.
//! Everything the node or the run's harness wrote (summary, error, log, branch, event
//! details) comes back framed or defused; the run token never leaves the store.

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{AxleMcp, Labels, Source, ToolError, Untrusted, fragment, timestamp};
use crate::domain::{Actor, FleetRunId, TaskEventKind, TaskId, TaskStatus, short_id};
use crate::store::{FleetRun, RunFilter, run_short};

const MAX_CHARS_DEFAULT: usize = 20_000;
const MAX_CHARS_MAX: usize = 100_000;
/// Most log lines read for the tail before the character budget cuts it.
const LOG_LINES: u32 = 500;
const INCLUDE: [&str; 4] = ["summary", "transcript", "log", "events"];

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunContextParams {
    /// Run id, or its short id (`run-` plus the id's last 8 hex digits).
    pub run: Option<String>,
    /// Task id: its newest run. Give `run` or `task`, not both.
    pub task: Option<String>,
    /// Which parts to return: `summary`, `transcript`, `log`, `events` (default all four).
    pub include: Option<Vec<String>>,
    /// Most characters of summary, evidence and log text together (default 20000, at most
    /// 100000).
    pub max_chars: Option<usize>,
}

type ToolResult = Result<Value, ToolError>;

/// The first `max` characters of `s`, with `…` when cut.
fn head(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        None => s.to_string(),
        Some((i, _)) => format!("{}…", &s[..i]),
    }
}

/// The last lines of `lines` that fit in `max` characters, oldest first, and whether any
/// were dropped. A single line longer than the budget keeps its end.
fn tail_lines(lines: &[String], max: usize) -> (String, bool) {
    let mut kept: Vec<&str> = Vec::new();
    let mut used = 0;
    for l in lines.iter().rev() {
        let n = l.chars().count() + 1;
        if used + n > max {
            if kept.is_empty() && max > 1 {
                let skip = l.chars().count() + 1 - max;
                let start = l.char_indices().nth(skip).map_or(l.len(), |(i, _)| i);
                return (format!("…{}", &l[start..]), true);
            }
            let text = kept.into_iter().rev().collect::<Vec<_>>().join("\n");
            return (text, true);
        }
        used += n;
        kept.push(l);
    }
    (kept.into_iter().rev().collect::<Vec<_>>().join("\n"), false)
}

/// A branch name safe to put in a shell command: git ref characters only.
fn safe_ref(b: &str) -> bool {
    !b.is_empty()
        && !b.starts_with('-')
        && b.len() <= 200
        && b.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.'))
}

/// The `Next` line: fetch the run's branch into a worktree, then claim the task if the run
/// released it. `pushed` says a PR of the task heads the run's branch; without one the
/// branch may exist only on the node, so an ended run says nothing reached origin.
fn next_line(run: &FleetRun, task: TaskId, status: TaskStatus, pushed: bool) -> Option<String> {
    let claim = (status == TaskStatus::Open).then(|| format!("task_claim {{ id: \"{task}\" }}"));
    if !pushed && run.ended_at.is_some() {
        let mut line = "no branch was pushed; re-run or claim the task".to_string();
        if let Some(c) = &claim {
            line = format!("{line}: {c}");
        }
        return Some(line);
    }
    let fetch = run
        .branch
        .as_deref()
        .filter(|b| pushed && safe_ref(b))
        .map(|b| {
            // An explicit refspec and `--track -b`: a fresh checkout has no local branch,
            // and an existing one is refused rather than reset.
            format!(
                "git fetch origin +refs/heads/{b}:refs/remotes/origin/{b} && \
                 git worktree add --track -b {b} ../{} origin/{b}",
                short_id(task)
            )
        });
    match (fetch, claim) {
        (Some(f), Some(c)) => Some(format!("{f}, then {c}")),
        (Some(f), None) => Some(f),
        (None, Some(c)) => Some(c),
        (None, None) => None,
    }
}

impl AxleMcp {
    async fn run_for(&self, p: &RunContextParams) -> Result<FleetRun, ToolError> {
        let store = &*self.state.store;
        let id: FleetRunId = match (p.run.as_deref(), p.task.as_deref()) {
            (Some(_), Some(_)) => return Err(ToolError::invalid("give run or task, not both")),
            (None, None) => return Err(ToolError::invalid("give run or task")),
            (Some(r), None) => match r.trim().parse() {
                Ok(id) => id,
                Err(_) => store
                    .fleet_run_by_short(r)
                    .await?
                    .ok_or_else(|| ToolError::invalid(format!("run {r:?} not found")))?,
            },
            (None, Some(t)) => {
                let task: TaskId = t
                    .trim()
                    .parse()
                    .map_err(|_| ToolError::invalid(format!("task id {t:?} is not a valid id")))?;
                let newest = store
                    .fleet_runs(&RunFilter {
                        task: Some(task),
                        limit: 1,
                        ..RunFilter::default()
                    })
                    .await?;
                return newest
                    .into_iter()
                    .next()
                    .ok_or_else(|| ToolError::invalid("this task has no fleet runs"));
            }
        };
        store
            .fleet_run(id)
            .await?
            .ok_or_else(|| ToolError::invalid("run not found"))
    }

    pub(super) async fn run_context_impl(&self, p: RunContextParams) -> ToolResult {
        let include = match &p.include {
            None => INCLUDE.to_vec(),
            Some(parts) => {
                let mut out = Vec::new();
                for part in parts {
                    let Some(known) = INCLUDE.iter().find(|k| **k == part.as_str()) else {
                        return Err(ToolError::invalid(format!(
                            "unknown include {part:?}: use summary, transcript, log or events"
                        )));
                    };
                    out.push(*known);
                }
                out
            }
        };
        let wants = |part: &str| include.contains(&part);
        let mut budget = p
            .max_chars
            .unwrap_or(MAX_CHARS_DEFAULT)
            .clamp(1, MAX_CHARS_MAX);
        let run = self.run_for(&p).await?;
        let store = &*self.state.store;
        let task = store
            .get_task(run.task_id)
            .await?
            .ok_or_else(|| ToolError::invalid("the run's task is gone"))?;
        let mut labels = Labels::new(store);
        let project = labels.project(run.project_id).await?;
        // Who wrote the run's text: its session's agent once bound, else its node.
        let session = match run.session_id {
            Some(s) => store.get_session(s).await?,
            None => None,
        };
        let agent = match &session {
            Some(s) => Some(labels.agent(s.agent_id).await?),
            None => None,
        };
        let author = match (&agent, &run.node_name) {
            (Some(a), _) => a.clone(),
            (None, Some(n)) => format!("fleet node {}", fragment(n, 80)),
            (None, None) => "fleet node".to_string(),
        };
        let frame = |text: &str| Untrusted::new(Source::peer(&author, &project), text).frame();

        // The only stored proof the branch reached origin: a PR of the task heads it.
        let pushed = match run.branch.as_deref() {
            Some(b) => store
                .task_prs(&[task.id])
                .await?
                .iter()
                .any(|pr| pr.head_ref.as_deref() == Some(b)),
            None => false,
        };
        let mut v = json!({
            "run": {
                "id": run.id,
                "short_id": run_short(run.id),
                "status": run.status.as_str(),
                "outcome": run.outcome.map(|o| o.as_str()),
                "node": run.node_name.as_deref().map(|n| fragment(n, 80)),
                "slot": run.slot,
                "harness": fragment(&run.harness, 40),
                "purpose": run.purpose.as_str(),
                "attempt": run.attempt,
                "retry_of": run.retry_of.map(run_short),
                "requested_by": fragment(&run.requested_by, 120),
                "reason": fragment(&run.reason, 40),
                "agent": agent,
                "session": run.session_id,
                "queued_at": timestamp(run.queued_at),
                "claimed_at": run.claimed_at.map(timestamp),
                "started_at": run.started_at.map(timestamp),
                "ended_at": run.ended_at.map(timestamp),
                "deadline_at": run.deadline_at.map(timestamp),
                "exit_code": run.exit_code,
                "error": run.error.as_deref().map(|e| frame(&head(e, 2_000))),
                "branch": run.branch.as_deref().map(&frame),
                "head_sha": run.head_sha.as_deref().map(|s| fragment(s, 64)),
            },
            "task": self.summary(&mut labels, &task).await?,
            // Where the node keeps the run's directory is the node's config; the server
            // does not know it.
            "workspace": null,
            "next": next_line(&run, task.id, task.status, pushed),
        });

        if wants("summary") {
            let summary = run.summary.as_deref().map(|s| {
                let cut = head(s, budget / 2);
                budget -= cut.chars().count().min(budget);
                frame(&cut)
            });
            // The `task_complete` report of the run's own session, if it completed the task.
            let done = match run.session_id {
                Some(sid) => store
                    .task_events(task.id)
                    .await?
                    .into_iter()
                    .rev()
                    .find(|e| {
                        e.kind == TaskEventKind::Done
                            && matches!(e.actor, Actor::Agent(_, s) if s == sid)
                    }),
                None => None,
            };
            let evidence = match done.and_then(|e| e.payload.map(|p| (e.actor, p))) {
                Some((actor, payload)) => {
                    let cut = head(&payload.to_string(), budget / 2);
                    budget -= cut.chars().count().min(budget);
                    Some(labels.wrap(actor, Some(run.project_id), &cut).await?)
                }
                None => None,
            };
            v["summary"] = json!(summary);
            v["evidence"] = json!(evidence);
        }

        if wants("transcript") {
            v["transcript"] = json!({
                "available": false,
                "reason": "transcript capture is not built yet: nodes upload the harness's \
                           raw output, not parsed assistant messages and tool calls",
            });
        }

        if wants("log") {
            let mut lines = store.fleet_run_log_tail(run.id, LOG_LINES + 1).await?;
            // One line more than kept tells whether older lines were left out.
            let older = lines.len() > LOG_LINES as usize;
            if older {
                lines.remove(0);
            }
            // Only stored, stream-labelled lines: the tail the node keeps at finish mixes in
            // the harness's stdout, so a run whose lines aged out has no tail here.
            let lines: Vec<String> = lines
                .into_iter()
                .map(|l| format!("{}: {}", l.stream, l.text))
                .collect();
            let (text, cut) = tail_lines(&lines, budget);
            let cut = cut || older;
            v["log"] = json!({
                "tail": (!text.is_empty()).then(|| frame(&text)),
                "cut": cut,
                "stored_bytes": run.log_bytes,
                "exit_code": run.exit_code,
            });
        }

        if wants("events") {
            let events: Vec<Value> = store
                .fleet_run_events(run.id)
                .await?
                .into_iter()
                .map(|e| {
                    let detail = match &e.detail {
                        Value::Null => None,
                        Value::Object(m) if m.is_empty() => None,
                        // `preparing` holds the node's free-text phase report; every other
                        // kind's detail is written by the server (finish events carry only
                        // the node's typed exit code and auth flag).
                        d if e.kind == "preparing" => Some(frame(&fragment(&d.to_string(), 300))),
                        d => Some(fragment(&d.to_string(), 300)),
                    };
                    json!({
                        "kind": fragment(&e.kind, 40),
                        "at": timestamp(e.at),
                        "detail": detail,
                    })
                })
                .collect();
            v["events"] = json!(events);
        }
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tails_keep_the_newest_lines_in_budget() {
        let lines: Vec<String> = ["one", "two", "three"].map(String::from).to_vec();
        assert_eq!(
            tail_lines(&lines, 100),
            ("one\ntwo\nthree".to_string(), false)
        );
        assert_eq!(tail_lines(&lines, 10), ("two\nthree".to_string(), true));
        assert_eq!(tail_lines(&lines, 4), ("…ree".to_string(), true));
        assert_eq!(head("abcdef", 3), "abc…");
        assert_eq!(head("abc", 3), "abc");
    }

    #[test]
    fn only_plain_refs_reach_the_next_line() {
        assert!(safe_ref("feat/axl-1234abcd-x"));
        assert!(!safe_ref("x; rm -rf ~"));
        assert!(!safe_ref("--upload-pack=evil"));
        assert!(!safe_ref(""));
    }
}
