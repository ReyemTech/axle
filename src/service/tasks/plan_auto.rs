//! `TaskService`'s automatic plan approval (`work.plan_auto_approve`): the offer recorded
//! with a submission, the queued decision and the owner's Stop. The gates are in
//! `service::plan_auto`.

use std::collections::HashMap;
use std::sync::Arc;

use time::OffsetDateTime;
use uuid::Uuid;

use super::{TaskError, TaskService, prefixed};
use crate::domain::{
    Actor, Address, Importance, Message, MessageId, MessageKind, PlanState, Task, TaskEventKind,
    TaskId, TaskStatus, WakeTrigger,
};
use crate::service::effects::EffectsService;
use crate::service::identity::Resolved;
use crate::service::plan_auto::{self as gates, Job, KIND, Verdict};
use crate::service::specs::Spec;
use crate::store::{
    LeaseUpdate, NewQueuedEffect, PendingWake, PlanAutoApproval, PlanAutoApproved, QueuedEffect,
    ReservationSource, StoreError, StoreResult, TransitionRequest,
};

/// What became of a submission's request for automatic approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanAutoState {
    /// `work.plan_auto_approve` is `off`: ordinary manual review.
    Off,
    /// It stays for manual review, for these reasons.
    Manual(Vec<String>),
    /// Axle approves it at `due` unless the owner stops it first.
    Pending { due: OffsetDateTime, mode: String },
    /// Axle approved it already (`immediate`).
    Approved,
}

/// The owner's Stop on one plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanAutoStop {
    /// Automatic approval is off for this plan; it waits for manual review.
    Stopped,
    /// Axle approved it before the Stop arrived.
    AlreadyApproved,
    /// Nothing was pending for this plan (stopped before, left manual, or replaced).
    NothingPending,
}

/// What a card or plan panel shows about a plan's automatic approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanAutoView {
    /// Due at `due`; `retry_at` is set after a transient failure. `why` is the submission's
    /// one-line reason (the planner's, or the paths it touches).
    Pending {
        due: OffsetDateTime,
        retry_at: Option<OffsetDateTime>,
        why: String,
    },
    /// The owner stopped it.
    Stopped,
    /// It stays manual, for these reasons.
    Manual(Vec<String>),
}

/// The offer a submission carries: its evidence, its queued decision and how the owner's
/// notification words it.
pub(super) struct Offer {
    pub(super) evidence: Option<serde_json::Value>,
    pub(super) effect: Option<NewQueuedEffect>,
    state: PlanAutoState,
}

impl Offer {
    /// The plan notification's subject, with the deadline when one is pending.
    pub(super) fn subject(&self, title: &str) -> String {
        let base = prefixed("Plan: ", title);
        match &self.state {
            PlanAutoState::Pending { mode, .. } if mode == "immediate" => {
                format!("{base} (auto-approval due now)")
            }
            PlanAutoState::Pending { due, .. } => format!(
                "{base} (auto-approves at {} unless you stop it)",
                utc_minute(*due)
            ),
            _ => base,
        }
    }
}

/// `2026-12-28 14:05 UTC`.
pub fn utc_minute(at: OffsetDateTime) -> String {
    let at = at.to_offset(time::UtcOffset::UTC);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02} UTC",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute()
    )
}

/// The owner-facing text of a stopped job's reason code.
fn code_text(code: &str) -> &'static str {
    match code {
        "reason" => "The planner's reason is invalid.",
        "not_owner_task" => {
            "The task was not filed by the owner or by an agent in its own project."
        }
        "size" => "The task is not sized XS or S.",
        "options" => "The plan offers options for the owner to choose from.",
        "open_question" => "The task has an open question for the owner.",
        "no_paths" => "The task declares no paths.",
        "tiers_broken" => "The risk tiers cannot be read.",
        "path_high" => "A declared path may touch high-risk files.",
        "path_not_low" => "A declared path has no explicit low-risk rule.",
        "migration" => "The plan may include a migration, contract or rebuild step.",
        "setting" => "The plan may add a setting.",
        "mode_changed" => "The automatic approval setting changed since the plan was submitted.",
        "stale" => "The plan was replaced, decided or released.",
        _ => "Automatic approval could not finish; review the plan manually.",
    }
}

/// The reasons a stopped job's `last_error_class` holds: one per line, each a reason code
/// (mapped to words) or, for failed gates, the gate's own words (which path failed).
fn reasons_of(stored: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in stored.lines().flat_map(|l| {
        // Older rows hold comma-joined codes.
        if l.contains(' ') {
            vec![l]
        } else {
            l.split(',').collect()
        }
    }) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let t = if line.contains(' ') {
            line.to_string()
        } else {
            code_text(line).to_string()
        };
        if !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

/// What one job row shows.
pub fn view_of(e: &QueuedEffect) -> Option<PlanAutoView> {
    let job: Job = serde_json::from_str(&e.payload_ref).ok()?;
    Some(match e.state.as_str() {
        "pending" | "leased" => PlanAutoView::Pending {
            due: job.due,
            retry_at: (e.last_error_class.is_some() && e.next_attempt_at > job.due)
                .then_some(e.next_attempt_at),
            why: String::new(),
        },
        "cancelled" if e.last_error_class.as_deref() == Some(gates::STOPPED) => {
            PlanAutoView::Stopped
        }
        "cancelled" => {
            PlanAutoView::Manual(reasons_of(e.last_error_class.as_deref().unwrap_or("")))
        }
        "dead" => PlanAutoView::Manual(vec![
            "Automatic approval failed after several attempts; review the plan manually.".into(),
        ]),
        _ => return None,
    })
}

/// The gates' inputs that come from the store, read fresh.
struct Gathered {
    imported: bool,
    /// The task's creator is an agent whose home project is the task's.
    creator_home: bool,
    open_mail: Vec<Message>,
    declared: Vec<String>,
    settings: crate::settings::Effective,
}

impl TaskService {
    async fn plan_auto_gather(&self, task: &Task) -> StoreResult<Gathered> {
        let imported = crate::service::task_sources::import_source_of(&*self.store, task)
            .await?
            .is_some();
        let creator_home = match task.created_by {
            Actor::Agent(a, _) => {
                self.store.get_agent(a).await?.and_then(|a| a.project_id) == Some(task.project_id)
            }
            Actor::Human => false,
        };
        let open_mail = self.store.open_owner_mail(task.id).await?;
        let mut declared: Vec<String> = self
            .store
            .live_reservations(Some(task.project_id), self.clock.now())
            .await?
            .into_iter()
            .filter(|r| r.task.id == task.id && r.source == ReservationSource::Declared)
            .flat_map(|r| r.paths)
            .collect();
        declared.sort();
        declared.dedup();
        // Never the cache: a decision must see the setting as it is now.
        let settings =
            crate::service::settings::effective_with_presets(&*self.store, Some(task.project_id))
                .await?;
        Ok(Gathered {
            imported,
            creator_home,
            open_mail,
            declared,
            settings,
        })
    }

    fn plan_auto_verdict(
        task: &Task,
        g: &Gathered,
        plan: &str,
        options: &[String],
        specs: &[Spec],
        reason: Option<&str>,
        order: bool,
    ) -> Verdict {
        let tiers = g.settings.auto_merge_tiers();
        let plan_low = g.settings.plan_low();
        gates::evaluate(&gates::Input {
            task,
            imported: g.imported,
            plan,
            options,
            specs,
            reason,
            creator_home: g.creator_home,
            open_questions: g.open_mail.iter().filter(|m| gates::is_question(m)).count(),
            declared: &g.declared,
            tiers: &tiers,
            plan_low: &plan_low,
            order,
        })
    }

    /// The offer for a plan about to be submitted as message `plan`.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn plan_auto_offer(
        &self,
        caller: &Resolved,
        task: &Task,
        plan: MessageId,
        body: &str,
        options: &[String],
        specs: &[Spec],
        reason: Option<String>,
        order: bool,
    ) -> Result<Offer, TaskError> {
        let g = self.plan_auto_gather(task).await?;
        let policy = g.settings.plan_auto_policy();
        let Some(delay) = gates::delay(policy) else {
            return Ok(Offer {
                evidence: None,
                effect: None,
                state: PlanAutoState::Off,
            });
        };
        let verdict =
            Self::plan_auto_verdict(task, &g, body, options, specs, reason.as_deref(), order);
        let now = self.clock.now();
        let mut evidence = serde_json::json!({
            "mode": policy.mode,
            "requested": reason.is_some(),
            "eligible": verdict.eligible(),
            "size": task.size,
            "paths": verdict.matched.iter().map(|(p, r)| serde_json::json!({"path": p, "rule": r})).collect::<Vec<_>>(),
        });
        if let Some(r) = &reason {
            evidence["reason"] = gates::check_reason(r).unwrap_or(r.trim()).into();
        }
        // Never written to `/auto/reason`: the decision feeds that key back into the gates.
        evidence["why"] = reason
            .as_deref()
            .and_then(|r| gates::check_reason(r).ok())
            .map_or_else(|| gates::summary(&verdict.matched), str::to_string)
            .into();
        if !verdict.eligible() {
            evidence["failures"] = serde_json::json!(verdict.reasons());
            evidence["codes"] = verdict.codes().into();
            return Ok(Offer {
                evidence: Some(evidence),
                effect: None,
                state: PlanAutoState::Manual(verdict.reasons()),
            });
        }
        let due = now + delay;
        evidence["due"] = serde_json::json!(
            due.format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_default()
        );
        let job = Job {
            task: task.id,
            session: caller.session.id,
            mode: policy.mode.to_string(),
            due,
        };
        Ok(Offer {
            evidence: Some(evidence),
            effect: Some(NewQueuedEffect {
                id: Uuid::now_v7(),
                kind: KIND.into(),
                effect_key: plan.to_string(),
                payload_ref: serde_json::to_string(&job).expect("a job serializes"),
                max_attempts: gates::MAX_ATTEMPTS,
                next_attempt_at: due,
                created_at: now,
            }),
            state: PlanAutoState::Pending {
                due,
                mode: policy.mode.to_string(),
            },
        })
    }

    /// After the submission committed: `immediate` decides at once. The task as it is now and
    /// the request's actual state.
    pub(super) async fn after_plan_offer(
        &self,
        task: Task,
        offer: &Offer,
    ) -> (Task, PlanAutoState) {
        let PlanAutoState::Pending { mode, .. } = &offer.state else {
            return (task, offer.state.clone());
        };
        if mode != "immediate" {
            return (task, offer.state.clone());
        }
        if let Err(e) = self.tick_plan_auto().await {
            eprintln!(
                "axl: immediate plan approval for task {} failed: {e}",
                task.id
            );
        }
        let now = self
            .store
            .get_task(task.id)
            .await
            .ok()
            .flatten()
            .unwrap_or(task);
        let key = offer
            .effect
            .as_ref()
            .map(|e| e.effect_key.clone())
            .unwrap_or_default();
        let state = match self.store.effects_by_key(KIND, &[key]).await {
            Ok(rows) => match rows.first().map(|e| (e.state.as_str(), view_of(e))) {
                Some(("done", _)) => PlanAutoState::Approved,
                Some((_, Some(PlanAutoView::Manual(r)))) => PlanAutoState::Manual(r),
                Some((_, Some(PlanAutoView::Stopped))) => {
                    PlanAutoState::Manual(vec!["The owner stopped automatic approval.".into()])
                }
                _ => offer.state.clone(),
            },
            Err(_) => offer.state.clone(),
        };
        (now, state)
    }

    /// The ticker behind automatic plan approval: a pass at once, then every
    /// `plan_auto::TICK`, until shutdown.
    pub(crate) async fn run_plan_auto_ticker(self: Arc<Self>, shutdown: crate::http::Shutdown) {
        let mut every = tokio::time::interval(gates::TICK);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = every.tick() => {
                    if let Err(e) = self.tick_plan_auto().await {
                        eprintln!("axl: plan approval pass failed: {e}");
                    }
                }
                () = shutdown.wait() => break,
            }
        }
    }

    /// One pass over the due plan decisions (at most `plan_auto::BATCH` per claim, until
    /// none are due). Each is decided on its own: one that fails is retried later and the
    /// rest still run. Returns how many plans it approved.
    pub async fn tick_plan_auto(&self) -> StoreResult<usize> {
        let mut approved = 0;
        // A bounded number of batches: a claim takes each due row once.
        for _ in 0..10 {
            let due = self
                .store
                .claim_effects_of_kind(
                    KIND,
                    crate::store::EffectClaim {
                        now: self.clock.now(),
                        lease: gates::LEASE,
                        limit: gates::BATCH,
                    },
                )
                .await?;
            if due.is_empty() {
                break;
            }
            let n = due.len();
            for e in due {
                match self.decide_plan_auto(&e).await {
                    Ok(true) => approved += 1,
                    Ok(false) => {}
                    Err(err) => {
                        eprintln!("axl: plan decision {} failed: {err}", e.effect_key);
                        let _ = EffectsService::new(self.store.clone())
                            .retry(&e, self.clock.now(), "transient")
                            .await;
                    }
                }
            }
            if n < gates::BATCH as usize {
                break;
            }
        }
        Ok(approved)
    }

    /// Leaves job `e` for manual review with `codes`.
    async fn plan_auto_manual(&self, e: &QueuedEffect, codes: &str) -> StoreResult<()> {
        self.store
            .cancel_effect_by_key(KIND, &e.effect_key, codes, self.clock.now())
            .await?;
        if let Ok(job) = serde_json::from_str::<Job>(&e.payload_ref)
            && let Some(task) = self.store.get_task(job.task).await?
        {
            // Boards and plan panels show the new state.
            self.changed(&task, TaskEventKind::PlanSubmitted).await;
        }
        Ok(())
    }

    /// Decides one claimed job: approves its plan when every gate still holds, else leaves
    /// it manual. `true` when it approved.
    async fn decide_plan_auto(&self, e: &QueuedEffect) -> StoreResult<bool> {
        let Ok(job) = serde_json::from_str::<Job>(&e.payload_ref) else {
            self.plan_auto_manual(e, "corrupt").await?;
            return Ok(false);
        };
        let Ok(plan) = e.effect_key.parse::<MessageId>() else {
            self.plan_auto_manual(e, "corrupt").await?;
            return Ok(false);
        };
        let Some(task) = self.store.get_task(job.task).await? else {
            self.plan_auto_manual(e, "stale").await?;
            return Ok(false);
        };
        let latest = self
            .latest_plan(task.id)
            .await
            .map_err(|err| StoreError::Conflict(err.to_string()))?;
        if task.status != TaskStatus::Planning
            || task.plan_state != PlanState::Submitted
            || task.owner_session_id != Some(job.session)
            || latest != Some(plan)
        {
            self.plan_auto_manual(e, "stale").await?;
            return Ok(false);
        }
        let now = self.clock.now();
        if now < job.due {
            // Never early: give the row back until its deadline.
            EffectsService::new(self.store.clone())
                .hold(e, now, job.due)
                .await?;
            return Ok(false);
        }
        let settings_read_at = self.clock.now();
        let g = self.plan_auto_gather(&task).await?;
        if g.settings.plan_auto_policy().mode != job.mode {
            self.plan_auto_manual(e, "mode_changed").await?;
            return Ok(false);
        }
        let Some(message) = self.store.get_message(plan).await? else {
            self.plan_auto_manual(e, "stale").await?;
            return Ok(false);
        };
        let submitted = self
            .store
            .latest_task_events(&[task.id], TaskEventKind::PlanSubmitted)
            .await?
            .into_iter()
            .next()
            .and_then(|ev| ev.payload)
            .unwrap_or_default();
        let specs: Vec<Spec> = submitted
            .get("specs")
            .and_then(|s| serde_json::from_value(s.clone()).ok())
            .unwrap_or_default();
        let reason = submitted
            .pointer("/auto/reason")
            .and_then(|r| r.as_str())
            .map(str::to_string);
        let verdict = Self::plan_auto_verdict(
            &task,
            &g,
            &message.body,
            &message.options,
            &specs,
            reason.as_deref(),
            submitted.get("order").is_some(),
        );
        if !verdict.eligible() {
            // The gates' own words, so the owner sees which path or step failed.
            self.plan_auto_manual(e, &verdict.reasons().join("\n"))
                .await?;
            return Ok(false);
        }
        let Some(token) = e.lease_token else {
            return Ok(false);
        };
        let why = reason
            .as_deref()
            .and_then(|r| gates::check_reason(r).ok())
            .map_or_else(|| gates::summary(&verdict.matched), str::to_string);
        let back = task.plan_only;
        let evidence = serde_json::json!({
            "plan": plan,
            "mode": job.mode,
            "due": job.due.format(&time::format_description::well_known::Rfc3339).unwrap_or_default(),
            "decided_at": now.format(&time::format_description::well_known::Rfc3339).unwrap_or_default(),
            "reason": reason,
            "why": why,
            "size": task.size,
            "paths": verdict.matched.iter().map(|(p, r)| serde_json::json!({"path": p, "rule": r})).collect::<Vec<_>>(),
        });
        let note = format!(
            "Approved automatically by Axle: every low-risk gate passed and the {} window \
             ended. {why}.",
            job.mode
        );
        let body = if back {
            format!(
                "Axle auto-approved your plan for \"{}\" (every low-risk gate passed). The \
                 task is back in the backlog and no longer yours. Stop here; do not start the \
                 work.",
                task.title
            )
        } else {
            format!(
                "Axle auto-approved your plan for \"{}\" (every low-risk gate passed and the \
                 owner did not stop it). The task is claimed by you now: go ahead with the \
                 work as planned.",
                task.title
            )
        };
        let reply = Message {
            id: MessageId::new(),
            project_id: Some(task.project_id),
            from: Actor::Human,
            to: Address::Session(job.session),
            subject: Some("plan approved".into()),
            body,
            importance: Importance::High,
            task_id: Some(task.id),
            reply_to: None,
            created_at: now,
            kind: MessageKind::System,
            options: Vec::new(),
        };
        let until = now + task.lease_ttl.unwrap_or(self.lease_ttl());
        let event = if back {
            self.event(
                task.id,
                Actor::Human,
                TaskEventKind::Backlogged,
                Some(
                    "plan approved automatically; back in the backlog until the human starts it"
                        .into(),
                ),
                Some(serde_json::json!({ "reason": "plan_approved", "auto": evidence })),
            )
        } else {
            self.event(
                task.id,
                Actor::Human,
                TaskEventKind::PlanApproved,
                Some(note),
                Some(serde_json::json!({ "auto": evidence })),
            )
        };
        let req = TransitionRequest {
            end_live_run: false,
            task: task.id,
            from: vec![TaskStatus::Planning],
            to: Some(if back {
                TaskStatus::Backlog
            } else {
                TaskStatus::Claimed
            }),
            owner: Some(job.session),
            lease: if back {
                LeaseUpdate::Clear
            } else {
                LeaseUpdate::Set(until)
            },
            clear_owner: back,
            now,
            token: None,
            event,
            plan_from: Some(vec![PlanState::Submitted]),
            plan_to: Some(PlanState::Approved),
            message: Some(reply.clone()),
            latest_plan: Some(plan),
            archive_plans: true,
            block: None,
            unblock: None,
            // Every gate was read on this version and claim generation of the task.
            version: Some(task.version),
            lease_epoch: Some(task.lease_epoch),
            sanctioned: Some(!back),
            plan_only: back.then_some(false),
        };
        let mut open_mail: Vec<MessageId> = g.open_mail.iter().map(|m| m.id).collect();
        open_mail.sort();
        let approval = PlanAutoApproval {
            effect: e.id,
            lease_token: token,
            transition: req,
            declared: g.declared.clone(),
            open_mail,
            settings_read_at,
            wake: (!back).then_some(PendingWake {
                session: job.session,
                task: Some(task.id),
                trigger: WakeTrigger::HumanDecision,
                from: None,
                at: now,
            }),
        };
        match self.store.approve_plan_auto(&approval).await? {
            PlanAutoApproved::Approved(done) => {
                self.after_transition(&done, &approval.transition.event, None)
                    .await;
                self.message_created(&reply).await;
                if !back && let Some(wake) = &self.wake {
                    // The pending wake is durable: the wake ticker retries it if this fails.
                    if let Err(err) = wake.fire_pending(job.session).await {
                        eprintln!("axl: failed to wake the builder of task {}: {err}", task.id);
                    }
                }
                Ok(true)
            }
            PlanAutoApproved::LeaseLost => Ok(false),
            PlanAutoApproved::Changed => {
                // Something moved under the gates: the next pass reads them again.
                EffectsService::new(self.store.clone())
                    .retry(e, self.clock.now(), "changed")
                    .await?;
                Ok(false)
            }
        }
    }

    /// The owner's Stop on plan `plan` of task `id`: its automatic approval is cancelled
    /// unless it already won. The plan stays submitted for manual review.
    pub async fn stop_plan_auto(
        &self,
        id: TaskId,
        plan: MessageId,
    ) -> Result<PlanAutoStop, TaskError> {
        let key = plan.to_string();
        let rows = self
            .store
            .effects_by_key(KIND, std::slice::from_ref(&key))
            .await?;
        let belongs = rows.first().is_some_and(|e| {
            serde_json::from_str::<Job>(&e.payload_ref).is_ok_and(|j| j.task == id)
        });
        // A Stop from a stale page names a replaced plan: the current one is not touched.
        if !belongs || self.latest_plan(id).await? != Some(plan) {
            return Ok(PlanAutoStop::NothingPending);
        }
        if self
            .store
            .cancel_effect_by_key(KIND, &key, gates::STOPPED, self.clock.now())
            .await?
        {
            if let Some(task) = self.store.get_task(id).await? {
                self.changed(&task, TaskEventKind::PlanSubmitted).await;
            }
            return Ok(PlanAutoStop::Stopped);
        }
        let rows = self.store.effects_by_key(KIND, &[key]).await?;
        Ok(match rows.first().map(|e| e.state.as_str()) {
            Some("done") => PlanAutoStop::AlreadyApproved,
            _ => PlanAutoStop::NothingPending,
        })
    }

    /// The automatic-approval state of each task's latest submission, by task, with the
    /// plan it decides: from its queued job, else from the submission's evidence when it
    /// stayed manual. Tasks whose latest submission recorded neither are left out.
    pub async fn plan_auto_views(
        &self,
        tasks: &[TaskId],
    ) -> StoreResult<HashMap<TaskId, (MessageId, PlanAutoView)>> {
        plan_auto_views(&*self.store, tasks).await
    }
}

/// [`TaskService::plan_auto_views`] on `store`.
pub async fn plan_auto_views(
    store: &dyn crate::store::Store,
    tasks: &[TaskId],
) -> StoreResult<HashMap<TaskId, (MessageId, PlanAutoView)>> {
    if tasks.is_empty() {
        return Ok(HashMap::new());
    }
    let events = store
        .latest_task_events(tasks, TaskEventKind::PlanSubmitted)
        .await?;
    plan_auto_views_of(store, events.iter()).await
}

/// [`plan_auto_views`] from each task's latest `plan_submitted` event, already read. Reads
/// the queue only when a submission recorded an automatic-approval state.
pub async fn plan_auto_views_of<'a>(
    store: &dyn crate::store::Store,
    events: impl IntoIterator<Item = &'a crate::domain::TaskEvent>,
) -> StoreResult<HashMap<TaskId, (MessageId, PlanAutoView)>> {
    let mut out = HashMap::new();
    let mut plans: Vec<(TaskId, MessageId, &serde_json::Value)> = Vec::new();
    for ev in events {
        let Some(p) = ev.payload.as_ref() else {
            continue;
        };
        if p.get("auto").is_none() {
            continue;
        }
        if let Some(plan) = p
            .get("plan")
            .and_then(|v| v.as_str())
            .and_then(|v| v.parse::<MessageId>().ok())
        {
            plans.push((ev.task_id, plan, p));
        }
    }
    if plans.is_empty() {
        return Ok(out);
    }
    let keys: Vec<String> = plans.iter().map(|(_, p, _)| p.to_string()).collect();
    let rows = store.effects_by_key(KIND, &keys).await?;
    let by_key: HashMap<&str, &QueuedEffect> =
        rows.iter().map(|e| (e.effect_key.as_str(), e)).collect();
    for (task, plan, payload) in plans {
        let view = match by_key
            .get(plan.to_string().as_str())
            .and_then(|e| view_of(e))
        {
            Some(PlanAutoView::Pending { due, retry_at, .. }) => PlanAutoView::Pending {
                due,
                retry_at,
                why: payload
                    .pointer("/auto/why")
                    .and_then(|w| w.as_str())
                    .unwrap_or_default()
                    .to_string(),
            },
            Some(v) => v,
            None => match payload.pointer("/auto/failures").and_then(|f| f.as_array()) {
                Some(failures) => PlanAutoView::Manual(
                    failures
                        .iter()
                        .filter_map(|f| f.as_str().map(str::to_string))
                        .collect(),
                ),
                None if payload.pointer("/auto/eligible").and_then(|e| e.as_bool())
                    == Some(true) =>
                {
                    PlanAutoView::Manual(vec![
                        "Its automatic decision is missing; review the plan manually.".into(),
                    ])
                }
                None => continue,
            },
        };
        out.insert(task, (plan, view));
    }
    Ok(out)
}
