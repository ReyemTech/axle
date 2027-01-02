//! Generic released and deployed signals: the one path that applies every such signal,
//! whatever reported it (`axl report`, the signed webhook, and later the GitHub releases and
//! deployments source).
//!
//! A signal is validated (`crate::delivery::signal`), matched to tasks by explicit id, exact
//! merge SHA or stored version, the tasks move with the core `advance_stage`, and the
//! signal is logged in `delivery_signals` with its outcome.

use uuid::Uuid;

use crate::delivery::signal::{
    DeploySignal, ReleaseSignal, SignalResult, TaskRef, deploy_message, is_sha, release_message,
};
use crate::delivery::stages::implied_between;
use crate::domain::{
    Actor, DeliverySignal, DeliveryStage, DeliveryVersion, DeploySource, Project, ProjectDelivery,
    ReleaseSource, SignalKind, SignalOutcome, SignalSource, Task, TaskEvent, TaskEventKind, TaskId,
    TaskStatus,
};
use crate::service::tasks::TaskError;
use crate::store::{SignalClaim, StageMove};

use super::{DeliveryError, DeliveryService};

/// How long a report holds the delivery id it claimed before another report with the same
/// id may take it over (its report died). Applying a signal takes well under a second.
const CLAIM_LEASE: time::Duration = time::Duration::seconds(60);

/// What a signal log row records besides its outcome.
struct LogEntry<'a> {
    id: Uuid,
    project: &'a Project,
    kind: SignalKind,
    source: SignalSource,
    version: &'a str,
    sha: Option<&'a str>,
    environment: Option<&'a str>,
    url: Option<&'a str>,
    delivery_id: Option<&'a str>,
    /// Set once this report holds the claim on `delivery_id` (the row `id`): every write it
    /// makes under the claim (a deploy note, the settle) is fenced on this token, so a report
    /// whose claim was taken over writes nothing more.
    token: Option<Uuid>,
}

impl DeliveryService {
    /// Sets the project's release and deploy sources, its tag prefix and its required
    /// environment (the stages are kept). The environment must pass `check_environment` and
    /// the prefix `check_tag_pattern`.
    pub async fn set_sources(
        &self,
        project: &Project,
        release: ReleaseSource,
        deploy: DeploySource,
        tag_pattern: Option<&str>,
        required_environment: &str,
    ) -> Result<ProjectDelivery, DeliveryError> {
        crate::delivery::signal::check_environment(required_environment)
            .map_err(DeliveryError::BadField)?;
        if let Some(p) = tag_pattern {
            crate::delivery::signal::check_tag_pattern(p).map_err(DeliveryError::BadField)?;
        }
        let project = self.live_project(project.id).await?;
        // Only these four change: the stages keep what is in force (`release_settings`).
        self.set_release_fields(
            &project,
            &[
                (
                    "delivery.release_source",
                    serde_json::json!(release.as_str()),
                ),
                ("delivery.deploy_source", serde_json::json!(deploy.as_str())),
                (
                    "delivery.tag_pattern",
                    serde_json::json!(tag_pattern.unwrap_or_default()),
                ),
                (
                    "delivery.required_environment",
                    serde_json::json!(required_environment),
                ),
            ],
        )
        .await?;
        let d = self.settings(&project).await?;
        Ok(d)
    }

    /// Applies a released signal: refused when the project's release source is `none` (or
    /// it has no stages); otherwise matches `s.tasks`, the tasks merged as each of
    /// `s.merge_shas` and, when given, as `s.sha` (a prefix), records the version with the
    /// matched tasks (none matched: recorded all the same), and moves each task before Released to Released (stages passed over
    /// implied). A delivery id the project already logged is `duplicate` and moves nothing.
    pub async fn apply_release(&self, s: ReleaseSignal) -> Result<SignalResult, DeliveryError> {
        let project = self.live_project(s.project).await?;
        let d = self.settings(&project).await?;
        let mut log = LogEntry {
            id: Uuid::now_v7(),
            project: &project,
            kind: SignalKind::Released,
            source: s.source,
            version: &s.version,
            sha: s.sha.as_deref(),
            environment: None,
            url: s.url.as_deref(),
            delivery_id: s.delivery_id.as_deref(),
            token: None,
        };
        if d.release_source == ReleaseSource::None || d.stages.is_empty() {
            let message = if d.stages.is_empty() {
                "delivery stages are off for this project"
            } else {
                "releases are turned off for this project"
            };
            return self.finish(&log, SignalOutcome::Refused, 0, message).await;
        }
        if let Some(done) = self.claim(&mut log, &s.version).await? {
            return Ok(done);
        }
        let applied = self.release_effects(&s, &project, log.id).await;
        self.settle(&log, applied).await
    }

    /// What a released signal does once it holds its delivery id: every step is safe to run
    /// again (a report that takes over an expired claim re-applies), so a task the same
    /// signal already moved counts as moved, and nothing happens twice.
    async fn release_effects(
        &self,
        s: &ReleaseSignal,
        project: &Project,
        signal: Uuid,
    ) -> Result<(SignalOutcome, u32, String), DeliveryError> {
        let named = self.resolve_refs(project, &s.tasks).await?;
        let mut matched = named.clone();
        for sha in s.merge_shas.iter().chain(s.sha.as_ref()) {
            let found = self
                .store
                .tasks_by_merge_sha(project.id, &sha.to_ascii_lowercase())
                .await?;
            extend_unique(&mut matched, found);
        }
        // A take-over re-applying this signal: the tasks it already moved.
        let moved_before = self.store.tasks_moved_by(signal).await?;
        extend_unique(&mut matched, moved_before.iter().copied());
        let (matched, held) = self
            .leave_cross_repo(matched, s.source, &named, &moved_before)
            .await?;
        // Recorded even when it ships no task: a deploy of it then resolves (to nothing), and
        // a source polling for new versions can tell it has seen this one.
        self.store
            .record_version(&DeliveryVersion {
                project_id: project.id,
                version: s.version.clone(),
                commit_sha: s.sha.clone(),
                url: s.url.clone(),
                released_at: self.clock.now(),
                task_ids: matched.clone(),
            })
            .await?;
        let detail = serde_json::json!({ "version": s.version, "url": s.url });
        let mut moved = 0;
        for &task in &matched {
            if self
                .move_task(task, DeliveryStage::Released, &detail, signal, "released")
                .await?
            {
                moved += 1;
            }
        }
        let outcome = outcome_of(&matched);
        let message = release_message(&s.version, !matched.is_empty(), moved) + &held_note(held);
        Ok((outcome, moved, message))
    }

    /// Applies a deployed signal: refused when the project's deploy source is `none` (or it
    /// has no stages). The version is tried as a stored release (its tasks), then, when it is
    /// 7 to 40 hex, as a merge-SHA prefix; `s.sha` (a prefix) and `s.tasks` add to the match.
    /// To the required environment (ASCII case ignored) the matched tasks move to Deployed;
    /// to another one each gets an `environment_deployed` note and nothing moves.
    pub async fn apply_deploy(&self, s: DeploySignal) -> Result<SignalResult, DeliveryError> {
        let project = self.live_project(s.project).await?;
        let d = self.settings(&project).await?;
        let mut log = LogEntry {
            id: Uuid::now_v7(),
            project: &project,
            kind: SignalKind::Deployed,
            source: s.source,
            version: &s.version,
            sha: s.sha.as_deref(),
            environment: Some(&s.environment),
            url: s.url.as_deref(),
            delivery_id: s.delivery_id.as_deref(),
            token: None,
        };
        if d.deploy_source == DeploySource::None || d.stages.is_empty() {
            let message = if d.stages.is_empty() {
                "delivery stages are off for this project"
            } else {
                "deploys are turned off for this project"
            };
            return self.finish(&log, SignalOutcome::Refused, 0, message).await;
        }
        let label = format!("{} {}", s.environment, s.version);
        if let Some(done) = self.claim(&mut log, &label).await? {
            return Ok(done);
        }
        let applied = self
            .deploy_effects(&s, &project, &d.required_environment, log.id, log.token)
            .await;
        self.settle(&log, applied).await
    }

    /// What a deployed signal does once it holds its delivery id; safe to run again, as
    /// `release_effects`.
    async fn deploy_effects(
        &self,
        s: &DeploySignal,
        project: &Project,
        required_environment: &str,
        signal: Uuid,
        token: Option<Uuid>,
    ) -> Result<(SignalOutcome, u32, String), DeliveryError> {
        let mut matched = Vec::new();
        match self.store.get_version(project.id, &s.version).await? {
            Some(v) => extend_unique(&mut matched, v.task_ids),
            None if is_sha(&s.version) => {
                let found = self
                    .store
                    .tasks_by_merge_sha(project.id, &s.version.to_ascii_lowercase())
                    .await?;
                extend_unique(&mut matched, found);
            }
            None => {}
        }
        if let Some(sha) = &s.sha {
            let found = self.store.tasks_by_merge_sha(project.id, sha).await?;
            extend_unique(&mut matched, found);
        }
        let named = self.resolve_refs(project, &s.tasks).await?;
        extend_unique(&mut matched, named.iter().copied());
        // A take-over re-applying this signal: the tasks it already moved (some may be done
        // now, which the SHA lookup leaves out).
        let moved_before = self.store.tasks_moved_by(signal).await?;
        extend_unique(&mut matched, moved_before.iter().copied());
        let (matched, held) = self
            .leave_cross_repo(matched, s.source, &named, &moved_before)
            .await?;
        // A version's tasks may since have closed; only open tasks of the project count (a
        // done task still delivering a late-linked PR among them), and those this same signal
        // finished (a take-over re-applying it).
        let mut open = Vec::new();
        for id in matched {
            let Some(t) = self.store.get_task(id).await? else {
                continue;
            };
            if t.project_id != project.id {
                continue;
            }
            // A done task with a late link (`store::late_link`) is still delivering its PR.
            let closed = match t.status {
                TaskStatus::Cancelled => true,
                TaskStatus::Done => !self
                    .store
                    .task_prs(&[t.id])
                    .await?
                    .iter()
                    .any(|p| crate::store::late_link(&t, p)),
                _ => false,
            };
            if !closed || self.moved_by(t.id, signal).await? {
                open.push(t);
            }
        }
        let required = s.environment.eq_ignore_ascii_case(required_environment);
        let mut count = 0;
        if required {
            let detail = serde_json::json!({
                "version": s.version,
                "environment": s.environment,
                "url": s.url,
            });
            for t in &open {
                if self
                    .move_task(t.id, DeliveryStage::Deployed, &detail, signal, "deployed")
                    .await?
                {
                    count += 1;
                }
            }
        } else {
            for t in &open {
                self.note_environment(t, s, signal, token).await?;
                count += 1;
            }
        }
        let ids: Vec<TaskId> = open.iter().map(|t| t.id).collect();
        let message = deploy_message(&s.environment, &s.version, !ids.is_empty(), count, required)
            + &held_note(held);
        Ok((outcome_of(&ids), count, message))
    }

    /// `matched` without the tasks whose open or merged PRs are in more than one repository,
    /// and how many it left out. Such a task moves to Released or Deployed only on the
    /// delivery engine's own evidence: the engine sends a GitHub signal naming the task
    /// (`named`) once every linked PR's own release or deployment shows. Any other signal (a
    /// generic report, or a GitHub one that only matched a merge SHA) cannot tell which
    /// repository shipped, so it leaves the task. Tasks this same signal moved already
    /// (`moved_before`, a take-over re-applying it) are kept.
    async fn leave_cross_repo(
        &self,
        matched: Vec<TaskId>,
        source: SignalSource,
        named: &[TaskId],
        moved_before: &[TaskId],
    ) -> Result<(Vec<TaskId>, usize), DeliveryError> {
        let engine = |id: &TaskId| source == SignalSource::Github && named.contains(id);
        let ask: Vec<TaskId> = matched
            .iter()
            .copied()
            .filter(|id| !engine(id) && !moved_before.contains(id))
            .collect();
        if ask.is_empty() {
            return Ok((matched, 0));
        }
        let prs = self.store.task_prs(&ask).await?;
        let (kept, left): (Vec<TaskId>, Vec<TaskId>) = matched
            .into_iter()
            .partition(|id| !ask.contains(id) || !cross_repo(*id, &prs));
        Ok((kept, left.len()))
    }

    /// The project as it is now (a project folded by a merge resolves to the one it moved
    /// into).
    async fn live_project(&self, id: crate::domain::ProjectId) -> Result<Project, DeliveryError> {
        Ok(self
            .store
            .get_project(id)
            .await?
            .ok_or(TaskError::UnknownProject)?)
    }

    /// The tasks `refs` name that belong to `project`, in order; unknown ones are skipped.
    async fn resolve_refs(
        &self,
        project: &Project,
        refs: &[TaskRef],
    ) -> Result<Vec<TaskId>, DeliveryError> {
        let mut out = Vec::new();
        for r in refs {
            let id = match r {
                TaskRef::Id(id) => match self.store.get_task(*id).await? {
                    Some(t) if t.project_id == project.id => Some(t.id),
                    _ => None,
                },
                TaskRef::Short(short) => self.store.task_by_short_id(project.id, short).await?,
            };
            if let Some(id) = id {
                extend_unique(&mut out, [id]);
            }
        }
        Ok(out)
    }

    /// Claims the signal's delivery id before anything moves: its log row is inserted now
    /// (`unmatched`, nothing matched; `finish` settles it), and the project's unique
    /// `(project_id, delivery_id)` index lets exactly one of two concurrent reports insert
    /// it. The other gets `duplicate`: the replay is logged (without its id, which the first
    /// row holds) and nothing moves. A signal without a delivery id claims nothing.
    async fn claim(
        &self,
        log: &mut LogEntry<'_>,
        label: &str,
    ) -> Result<Option<SignalResult>, DeliveryError> {
        let Some(id) = log.delivery_id else {
            return Ok(None);
        };
        let now = self.clock.now();
        let token = Uuid::now_v7();
        let claim = self
            .store
            .claim_signal(
                &self.signal_row(log, SignalOutcome::Unmatched, 0),
                token,
                now + CLAIM_LEASE,
                now,
            )
            .await?;
        let busy = match claim {
            SignalClaim::Claimed(row) => {
                // A take-over settles the expired claim's row, so its stage rows and notes
                // (keyed by the row id) are the ones a re-apply finds.
                log.id = row;
                log.token = Some(token);
                return Ok(None);
            }
            SignalClaim::Settled => false,
            SignalClaim::Busy => true,
        };
        let replay = LogEntry {
            id: Uuid::now_v7(),
            delivery_id: None,
            token: None,
            ..*log
        };
        let kind = log.kind.as_str();
        let message = if busy {
            format!(
                "{kind} {label}: delivery {id} is being applied by another report; nothing moved"
            )
        } else {
            format!("{kind} {label}: delivery {id} was already applied; nothing moved")
        };
        Ok(Some(
            self.finish(&replay, SignalOutcome::Duplicate, 0, &message)
                .await?,
        ))
    }

    /// Settles a claimed signal with what its effects did. When they failed, the claim is
    /// given back (best effort) so a retry with the same delivery id applies at once; a
    /// report that died holding it is taken over once `CLAIM_LEASE` has run out.
    async fn settle(
        &self,
        log: &LogEntry<'_>,
        applied: Result<(SignalOutcome, u32, String), DeliveryError>,
    ) -> Result<SignalResult, DeliveryError> {
        let done = match applied {
            Ok((outcome, matched, message)) => self.finish(log, outcome, matched, &message).await,
            Err(e) => Err(e),
        };
        match done {
            // Another report took over this claim (this one stalled past its lease): it
            // applies the signal; this one stopped at its next fenced write.
            Err(DeliveryError::ClaimLost) => Ok(SignalResult {
                outcome: SignalOutcome::Duplicate,
                matched: 0,
                message: format!(
                    "{} {}: delivery {} was taken over by another report; nothing more applied",
                    log.kind.as_str(),
                    log.version,
                    log.delivery_id.unwrap_or_default()
                ),
            }),
            Err(e) => {
                if let Some(token) = log.token
                    && let Err(a) = self
                        .store
                        .abandon_signal(log.id, token, self.clock.now())
                        .await
                {
                    eprintln!("axl: could not give back delivery claim {}: {a}", log.id);
                }
                Err(e)
            }
            ok => ok,
        }
    }

    /// Whether `signal` moved `task` (one of its stage rows carries the signal's id).
    async fn moved_by(&self, task: TaskId, signal: Uuid) -> Result<bool, DeliveryError> {
        Ok(self
            .store
            .task_stages(task)
            .await?
            .iter()
            .any(|r| r.signal_id == Some(signal)))
    }

    /// The log row of `log` with `outcome`.
    fn signal_row(
        &self,
        log: &LogEntry<'_>,
        outcome: SignalOutcome,
        matched: u32,
    ) -> DeliverySignal {
        DeliverySignal {
            id: log.id,
            project_id: log.project.id,
            kind: log.kind,
            source: log.source,
            version: Some(log.version.to_string()),
            sha: log.sha.map(str::to_string),
            environment: log.environment.map(str::to_string),
            url: log.url.map(str::to_string),
            delivery_id: log.delivery_id.map(str::to_string),
            outcome,
            matched,
            received_at: self.clock.now(),
        }
    }

    /// Logs the signal with its outcome (or settles the row `claim` inserted) and returns
    /// the result.
    async fn finish(
        &self,
        log: &LogEntry<'_>,
        outcome: SignalOutcome,
        matched: u32,
        message: &str,
    ) -> Result<SignalResult, DeliveryError> {
        if let Some(token) = log.token {
            if !self
                .store
                .settle_signal(log.id, token, outcome, matched)
                .await?
            {
                return Err(DeliveryError::ClaimLost);
            }
        } else {
            self.store
                .insert_signal(&self.signal_row(log, outcome, matched))
                .await?;
        }
        Ok(SignalResult {
            outcome,
            matched,
            message: message.to_string(),
        })
    }

    /// Moves `task` forward to `to` (stages passed over implied) and announces it. `true`
    /// when it moved, now or earlier by this same signal; `false` when it is closed or
    /// another signal got it there.
    async fn move_task(
        &self,
        task: TaskId,
        to: DeliveryStage,
        detail: &serde_json::Value,
        signal: Uuid,
        word: &str,
    ) -> Result<bool, DeliveryError> {
        let own = self
            .store
            .task_stages(task)
            .await?
            .iter()
            .map(|r| r.stage)
            .max();
        if own >= Some(to) {
            // Already there: moved by this same signal before (a take-over re-applying it)
            // counts as moved.
            return self.moved_by(task, signal).await;
        }
        let Some(moved) = self
            .store
            .advance_stage(&StageMove {
                task,
                to,
                implied: implied_between(own, to),
                signal_id: Some(signal),
                detail: Some(detail.clone()),
                actor: Actor::Human,
                token: None,
                now: self.clock.now(),
                unblock: Some(self.unblock_rule()),
            })
            .await?
        else {
            return Ok(false);
        };
        self.publish_unblocked(&moved.unblocked).await;
        let kind = if moved.delivered {
            TaskEventKind::Delivered
        } else {
            TaskEventKind::StageReached
        };
        let note = format!(
            "{word} ({})",
            detail["version"].as_str().unwrap_or_default()
        );
        self.notifier()
            .announce(
                &moved.task,
                kind,
                Some(&note),
                Actor::Human,
                None,
                &moved.children_complete,
                &moved.ancestors,
            )
            .await;
        Ok(true)
    }

    /// Records a deploy to another environment on `task`'s history; it moves nothing. Under
    /// a claim (`token`) the note is written only while the claim is this report's and only
    /// once per signal, both checked in the write itself; `ClaimLost` when it was taken over.
    async fn note_environment(
        &self,
        task: &Task,
        s: &DeploySignal,
        signal: Uuid,
        token: Option<Uuid>,
    ) -> Result<(), DeliveryError> {
        let signal_text = signal.to_string();
        let event = TaskEvent {
            id: Uuid::now_v7(),
            task_id: task.id,
            at: self.clock.now(),
            actor: Actor::Human,
            kind: TaskEventKind::EnvironmentDeployed,
            note: Some(format!("deployed to {} ({})", s.environment, s.version)),
            payload: Some(serde_json::json!({
                "environment": s.environment,
                "version": s.version,
                "url": s.url,
                "signal": signal_text,
            })),
        };
        if let Some(token) = token {
            if !self.store.append_signal_note(&event, signal, token).await? {
                return Err(DeliveryError::ClaimLost);
            }
            self.notifier()
                .changed(task, TaskEventKind::EnvironmentDeployed)
                .await;
            return Ok(());
        }
        // Without a delivery id there is no claim and no re-apply: noted once per signal.
        let noted = self
            .store
            .task_events_page(
                task.id,
                Some(TaskEventKind::EnvironmentDeployed),
                None,
                1000,
            )
            .await?
            .iter()
            .any(|e| {
                e.payload
                    .as_ref()
                    .and_then(|p| p.get("signal"))
                    .and_then(|v| v.as_str())
                    == Some(signal_text.as_str())
            });
        if noted {
            return Ok(());
        }
        self.store.append_task_event(&event).await?;
        self.notifier()
            .changed(task, TaskEventKind::EnvironmentDeployed)
            .await;
        Ok(())
    }
}

/// Whether `task`'s open or merged GitHub PRs in `prs` are in more than one repository.
fn cross_repo(task: TaskId, prs: &[crate::domain::TaskPr]) -> bool {
    let mut repos = prs
        .iter()
        .filter(|p| p.task_id == task && p.number.is_some())
        .filter(|p| p.state != crate::domain::PrState::Closed)
        .map(|p| p.repo.as_str());
    let Some(first) = repos.next() else {
        return false;
    };
    repos.any(|r| !r.eq_ignore_ascii_case(first))
}

/// What a result line adds for the tasks `leave_cross_repo` left out.
fn held_note(held: usize) -> String {
    match held {
        0 => String::new(),
        1 => "; 1 task with PRs in several repositories left to the delivery engine".into(),
        n => format!("; {n} tasks with PRs in several repositories left to the delivery engine"),
    }
}

/// `applied` when the signal matched a task, else `unmatched`.
fn outcome_of(matched: &[TaskId]) -> SignalOutcome {
    if matched.is_empty() {
        SignalOutcome::Unmatched
    } else {
        SignalOutcome::Applied
    }
}

/// Appends the ids of `more` that `out` lacks.
fn extend_unique(out: &mut Vec<TaskId>, more: impl IntoIterator<Item = TaskId>) {
    for id in more {
        if !out.contains(&id) {
            out.push(id);
        }
    }
}
