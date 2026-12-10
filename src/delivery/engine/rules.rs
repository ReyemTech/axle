//! The rule pass: after each shadow drain, every in-flight PR with a stored snapshot goes
//! through `decide`, the executor records the decisions, and the comparator writes how they
//! compare with what the old poller did. It reads tasks, notes and `task_prs` and writes
//! only `engine_actions` and `engine_shadow_diffs`.

use std::sync::Arc;

use serde_json::json;
use uuid::Uuid;

use super::compare::{CAP_COMMENT, NoteSeen, SHADOW_WINDOW, engine_side, old_side, verdict};
use super::decide::marks::{PATCH_HASH, REVIEWED_COMMITS, REVIEWED_HEAD};
use super::decide::{REVIEW_REQUEST_TIMEOUT, RULES, RuleContext, TaskLink, decide};
use super::execute::{Executor, PrDecisions};
use super::model::{ForgeKind, ForgeRepo, PrSnapshot};
use super::review::ReviewService;
use crate::clock::Clock;
use crate::delivery::github::credentials::{GithubCredentials, TokenPurpose};
use crate::delivery::github::poller::LogSink;
use crate::delivery::links::RepoRef;
use crate::domain::{MessageKind, TaskPr};
use crate::store::{
    ENGINE_LIST_MAX, EngineActionFilter, EngineMark, InFlight, PrKey, ShadowDiffFilter,
    ShadowDiffWrite, Store, StoreResult,
};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PassReport {
    /// PRs decided on.
    pub prs: usize,
    pub decisions: usize,
    /// Shadow diffs written.
    pub diffs: usize,
}

pub struct RulePass {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    host: String,
    /// The provider writes would use; `None` means no write credential anywhere. Shadow mode
    /// resolves it as live mode would, so `review_round` decides on the same write-credential
    /// availability as the old poller (which requests rounds with the merge token). Nothing is
    /// sent: each action is recorded as pending, "not sent (shadow)", with the key of the
    /// credential it would use.
    write: Option<Arc<dyn GithubCredentials>>,
    reviewer: Arc<dyn ReviewService>,
    executor: Executor,
    log: LogSink,
}

/// The old poller's review marks on `pr` as in-memory engine marks: the commits Codex
/// reviewed and the reviewed head's patch hash (the facts DE 7 backfills). Its request marks
/// are left out: the engine proves a pending request from the snapshot.
pub fn virtual_marks(key: &PrKey, pr: &TaskPr, now: time::OffsetDateTime) -> Vec<EngineMark> {
    let marks = &pr.review_marks;
    let mut out = Vec::new();
    let head = pr.head_sha.clone().unwrap_or_default();
    if !marks.codex_commits.is_empty() {
        out.push(EngineMark {
            key: key.clone(),
            head_sha: head.clone(),
            rule: "review_round".into(),
            detail: json!({ REVIEWED_COMMITS: marks.codex_commits }),
            created_at: now,
        });
    }
    if let (Some(h), Some(hash)) = (&marks.diff_head, &marks.diff_hash) {
        out.push(EngineMark {
            key: key.clone(),
            head_sha: h.clone(),
            rule: "review_round".into(),
            detail: json!({ REVIEWED_HEAD: h, PATCH_HASH: hash }),
            created_at: now,
        });
    }
    out
}

/// The review-cap comment on `s`'s PR, as the comparator's `CAP_COMMENT` evidence entry.
fn cap_comment(s: &PrSnapshot, reviewer: &dyn ReviewService) -> Option<NoteSeen> {
    s.conversation
        .comments
        .iter()
        .filter(|c| reviewer.is_cap_note(&c.body))
        .map(|c| c.created_at)
        .min()
        .map(|at| NoteSeen {
            subject: CAP_COMMENT.to_string(),
            body: String::new(),
            at,
        })
}

impl RulePass {
    pub fn new(
        store: Arc<dyn Store>,
        clock: Arc<dyn Clock>,
        host: String,
        write: Option<Arc<dyn GithubCredentials>>,
        reviewer: Arc<dyn ReviewService>,
        log: LogSink,
    ) -> Self {
        Self {
            executor: Executor::shadow(store.clone()),
            store,
            clock,
            host,
            write,
            reviewer,
            log,
        }
    }

    /// The write credential's key (`CredentialSource::key`) for `repo`, or `None` (no provider,
    /// none for the repo, or it cannot be used).
    async fn write_key(&self, repo: &RepoRef) -> Option<String> {
        let write = self.write.as_ref()?;
        match write.source_for(repo, TokenPurpose::Merge).await {
            Ok(source) => source.map(|s| s.key()),
            Err(e) => {
                (self.log)(format!("engine: write credential for {repo}: {e}"));
                None
            }
        }
    }

    /// Decides, records and compares every in-flight PR with a snapshot. A failure on one PR
    /// is logged and the pass goes on.
    pub async fn run(&self) -> PassReport {
        let mut report = PassReport::default();
        let in_flight = match self.store.delivery_in_flight().await {
            Ok(rows) => rows,
            Err(e) => {
                (self.log)(format!("engine: rule pass: {e}"));
                return report;
            }
        };
        for f in &in_flight {
            match self.one(f, &mut report).await {
                Ok(()) => {}
                Err(e) => (self.log)(format!(
                    "engine: rule pass {}#{}: {e}",
                    f.pr.repo,
                    f.pr.number.unwrap_or_default()
                )),
            }
        }
        match self.sweep(&mut report).await {
            Ok(()) => {}
            Err(e) => (self.log)(format!("engine: rule pass: sweep: {e}")),
        }
        report
    }

    /// Closes the comparisons the per-PR pass no longer reaches: a (PR, head, rule) whose
    /// head was replaced, or whose task left the in-flight set, inside the window. Each
    /// recent decision group (the newest `ENGINE_LIST_MAX` rows) without a shadow diff is
    /// compared once its window ran out, against the task's notes and its PR row as they are
    /// now (a note or mark the old poller wrote for that head is still there).
    async fn sweep(&self, report: &mut PassReport) -> StoreResult<()> {
        use std::collections::{HashMap, HashSet};
        let now = self.clock.now();
        let rows = self
            .store
            .list_engine_actions(&EngineActionFilter {
                limit: ENGINE_LIST_MAX,
                ..EngineActionFilter::default()
            })
            .await?;
        let diffs: HashSet<(PrKey, String, String, Option<Uuid>)> = self
            .store
            .list_shadow_diffs(&ShadowDiffFilter {
                limit: ENGINE_LIST_MAX,
                ..ShadowDiffFilter::default()
            })
            .await?
            .into_iter()
            .map(|d| (d.key, d.head_sha, d.rule, d.task_id))
            .collect();
        type Group = (PrKey, String, String, Uuid);
        let mut groups: HashMap<Group, Vec<_>> = HashMap::new();
        for r in rows {
            let Some(task) = r.task_id else { continue };
            if r.key.host != self.host {
                continue;
            }
            groups
                .entry((r.key.clone(), r.head_sha.clone(), r.rule.clone(), task))
                .or_default()
                .push(r);
        }
        let mut notes_of: HashMap<Uuid, Vec<NoteSeen>> = HashMap::new();
        for ((key, head, rule, task), rows) in groups {
            if diffs.contains(&(key.clone(), head.clone(), rule.clone(), Some(task))) {
                continue;
            }
            let Some(rule) = RULES.iter().copied().find(|r| r.as_str() == rule) else {
                continue;
            };
            let Some(e) = engine_side(&rows) else {
                continue;
            };
            // Only a window that ran out: a live one is the per-PR pass's.
            if now < e.acted_at.unwrap_or(e.first_seen) + SHADOW_WINDOW {
                continue;
            }
            let task_id = crate::domain::TaskId::from(task);
            let Some(pr) = self
                .store
                .task_prs(&[task_id])
                .await?
                .into_iter()
                .find(|p| {
                    p.number == Some(key.number)
                        && RepoRef::parse(&p.repo).is_some_and(|r| r.to_string() == key.repo_path)
                })
            else {
                continue;
            };
            if let std::collections::hash_map::Entry::Vacant(slot) = notes_of.entry(task) {
                let notes = self
                    .store
                    .task_thread(task_id)
                    .await?
                    .into_iter()
                    .filter(|m| m.kind == MessageKind::System)
                    .filter_map(|m| {
                        m.subject.map(|subject| NoteSeen {
                            subject,
                            body: m.body,
                            at: m.created_at,
                        })
                    })
                    .collect();
                slot.insert(notes);
            }
            let mut notes = notes_of[&task].clone();
            if let Some(snap) = self
                .store
                .pr_snapshot(&key)
                .await?
                .and_then(|s| PrSnapshot::from_stored(&s).ok())
            {
                notes.extend(cap_comment(&snap, &*self.reviewer));
            }
            let notes = &notes;
            let o = old_side(
                rule,
                &pr.repo,
                key.number,
                &pr.review_marks,
                notes,
                &head,
                e.first_seen - SHADOW_WINDOW,
            );
            let Some(v) = verdict(&e, &o, now) else {
                continue;
            };
            self.store
                .upsert_shadow_diff(&ShadowDiffWrite {
                    key: &key,
                    head_sha: &head,
                    rule: rule.as_str(),
                    task_id: Some(task),
                    verdict: v,
                    engine_decision: e.decision,
                    engine_reason: &e.reason,
                    old_reason: &o.reason,
                    engine_kind: e.kind.as_deref(),
                    old_kind: o.kind,
                    engine_action_id: e.action_id,
                    now,
                })
                .await?;
            report.diffs += 1;
        }
        Ok(())
    }

    async fn one(&self, f: &InFlight, report: &mut PassReport) -> StoreResult<()> {
        let (Some(number), Some(repo)) = (f.pr.number, RepoRef::parse(&f.pr.repo)) else {
            return Ok(());
        };
        let key = ForgeRepo {
            forge: ForgeKind::Github,
            host: self.host.clone(),
            path: repo.to_string(),
        }
        .key(number);
        let Some(stored) = self.store.pr_snapshot(&key).await? else {
            return Ok(());
        };
        let snap = match PrSnapshot::from_stored(&stored) {
            Ok(s) => s,
            Err(e) => {
                (self.log)(format!("engine: snapshot {}#{number}: {e}", repo));
                return Ok(());
            }
        };
        let now = self.clock.now();
        let max = crate::service::settings::effective(&*self.store, Some(f.task.project_id))
            .await?
            .review_max_rounds();
        let credential = self.write_key(&repo).await;
        let mut marks = self.store.engine_marks(&key).await?;
        marks.extend(virtual_marks(&key, &f.pr, now));
        let task_id: Uuid = f.task.id.as_uuid();
        let ctx = RuleContext {
            task: Some(TaskLink {
                task_id,
                status: f.task.status,
            }),
            review_max_rounds: max,
            review_timeout: REVIEW_REQUEST_TIMEOUT,
            can_write: credential.is_some(),
            reviewer: &*self.reviewer,
        };
        let decisions = decide(&snap, &marks, &ctx, now);
        let head = snap.change.head_sha.as_str();
        self.executor
            .record(
                &PrDecisions {
                    key: &key,
                    head_sha: head,
                    task_id: Some(task_id),
                    credential: credential.as_deref(),
                    decisions: &decisions,
                },
                now,
            )
            .await?;
        report.prs += 1;
        report.decisions += decisions.len();

        let notes: Vec<NoteSeen> = self
            .store
            .task_thread(f.task.id)
            .await?
            .into_iter()
            .filter(|m| m.kind == MessageKind::System)
            .filter_map(|m| {
                m.subject.map(|subject| NoteSeen {
                    subject,
                    body: m.body,
                    at: m.created_at,
                })
            })
            .collect();
        let mut notes = notes;
        notes.extend(cap_comment(&snap, &*self.reviewer));
        for rule in RULES {
            let rows = self
                .store
                .list_engine_actions(&EngineActionFilter {
                    repo_path: Some(key.repo_path.clone()),
                    number: Some(number),
                    head_sha: Some(head.to_string()),
                    rule: Some(rule.as_str().to_string()),
                    task_id: Some(task_id),
                    ..EngineActionFilter::default()
                })
                .await?;
            let rows: Vec<_> = rows
                .into_iter()
                .filter(|r| r.key.forge == key.forge && r.key.host == key.host)
                .collect();
            let Some(e) = engine_side(&rows) else {
                continue;
            };
            let o = old_side(
                rule,
                &f.pr.repo,
                number,
                &f.pr.review_marks,
                &notes,
                head,
                e.first_seen - SHADOW_WINDOW,
            );
            let Some(v) = verdict(&e, &o, now) else {
                continue;
            };
            self.store
                .upsert_shadow_diff(&ShadowDiffWrite {
                    key: &key,
                    head_sha: head,
                    rule: rule.as_str(),
                    task_id: Some(task_id),
                    verdict: v,
                    engine_decision: e.decision,
                    engine_reason: &e.reason,
                    old_reason: &o.reason,
                    engine_kind: e.kind.as_deref(),
                    old_kind: o.kind,
                    engine_action_id: e.action_id,
                    now,
                })
                .await?;
            report.diffs += 1;
        }
        Ok(())
    }
}
