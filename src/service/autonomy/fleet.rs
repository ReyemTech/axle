//! Automatic dispatch (fleets design, phase 5, owner's decision 12): when pick up or chain
//! leaves a task no idle session could take, autonomy queues a fleet run for it instead.
//! Every gate is autonomy's own: the pass reaches this only when the project gates (mode,
//! wake-ups paused, quiet hours) hold nothing, and only with tasks pick up offered (sit time,
//! backoff). This adds the project's `fleet.auto_dispatch`, the API holds, the subscription
//! gate on the node's account (`capacity`), the nodes' free capacity and the
//! `FleetPolicy` limit, which the store enforces in its guarded insert.

use time::OffsetDateTime;

use crate::domain::{FleetRunId, PlanState, Project, Task, WakeTrigger};
use crate::service::capacity::{self, Candidate};
use crate::service::fleet_credentials::{VaultBindings, harness_ready, on_api_key};
use crate::settings::Effective;
use crate::shared::links::is_github_key;
use crate::store::{NewRun, NodeStatus, RunFilter, RunPurpose, StoreResult, placeable};

use super::{AutonomyService, ProjectStatus};

/// `NewRun::reason` of a run autonomy queued.
pub const REASON: &str = "autonomy";

impl AutonomyService {
    /// Queues a fleet run for each of `left` (pick order) that no idle session took, while
    /// the gates above hold nothing; returns how many were queued.
    pub(super) async fn fleet_dispatch(
        &self,
        project: &Project,
        eff: &Effective,
        status: &ProjectStatus,
        left: Vec<Task>,
        now: OffsetDateTime,
    ) -> StoreResult<u32> {
        if left.is_empty()
            || !eff.fleet_auto_dispatch()
            || !is_github_key(&project.key)
            || !status.api_holds.is_empty()
        {
            return Ok(0);
        }
        let default_harness = eff.fleet_default_harness();
        let (node, labels) = (eff.fleet_node(), eff.fleet_labels());
        // Nodes the project's placement admits that are online now, with their own account
        // readings for the subscription gate (a `local` credential is the machine's login).
        let mut nodes = Vec::new();
        for n in self.store.fleet_nodes().await? {
            if n.status != NodeStatus::Active
                || !n.online(now)
                || !placeable(&n, node.as_deref(), &labels)
            {
                continue;
            }
            let rows = crate::service::fleet::node_limits(&*self.store, &n.name).await?;
            nodes.push((n, rows));
        }
        if nodes.is_empty() {
            return Ok(0);
        }
        let vault = VaultBindings::usable(&*self.store, now, self.secret_key.as_ref()).await?;
        let policy_max = self
            .lifecycle
            .fleet_limits(Some(project.id))
            .max_concurrent_runs;
        let a = eff.autonomy();
        let today = self.today_starts();
        let mut queued = 0;
        for task in left {
            // The task's eligibility: a harness pin picks the harness, a host pin the node
            // (which must agree with the project's own node pin). The run carries both, so
            // the claim's harness and `require_node` match enforce them.
            let e = &task.eligibility;
            let harness = e.harness.clone().unwrap_or_else(|| default_harness.clone());
            let require_node = match (e.host.as_deref(), node.as_deref()) {
                (Some(h), Some(p)) if h != p => continue,
                (Some(h), _) => Some(h.to_string()),
                (None, p) => p.map(str::to_string),
            };
            // The nodes that can take it, kept by the subscription gate, fail-open as for
            // sessions. A harness on a vault API key does not spend the node's subscription,
            // so its readings do not hold it.
            let candidates = nodes
                .iter()
                .filter(|(n, _)| {
                    require_node.as_deref().is_none_or(|r| r == n.name)
                        && n.harnesses.iter().any(|h| {
                            h.name == harness
                                && harness_ready(n.id, h, &vault)
                                && crate::shared::fleet::version_accepted(&h.name, &h.version)
                        })
                })
                .map(|(n, rows)| {
                    let keyed = n
                        .harnesses
                        .iter()
                        .any(|h| h.name == harness && on_api_key(n.id, h, &vault));
                    let account_ref = n
                        .harnesses
                        .iter()
                        .find(|h| h.name == harness)
                        .and_then(|h| h.account_ref.as_deref());
                    let rows: Vec<_> = rows
                        .iter()
                        .filter(|l| !keyed && l.key.harness == harness)
                        .cloned()
                        .collect();
                    Candidate {
                        headroom: capacity::headroom_for_offer(&rows, account_ref, now),
                        item: n.capacity,
                    }
                })
                .collect();
            let kept = capacity::gate(
                candidates,
                status.limit_percent,
                WakeTrigger::AutonomyPickup,
            );
            // Never reserve more tasks than the kept nodes can start: a run past their
            // capacity would keep its task from a session that comes online later. The store
            // counts the scope's live runs against it in the guarded insert.
            let capacity: u32 = kept.iter().map(|c| c.item).sum();
            if capacity == 0 {
                continue;
            }
            let max_live = policy_max.map_or(capacity, |n| n.min(capacity));
            // Autonomy's per-task cap: at most `work.autonomy_max_nudges` runs a day.
            let tries = self
                .store
                .fleet_runs(&RunFilter {
                    task: Some(task.id),
                    live_only: false,
                    unsettled: false,
                    ended_only: false,
                    limit: 50,
                })
                .await?
                .iter()
                .filter(|r| r.reason == REASON && r.queued_at >= today)
                .count();
            if tries >= a.max_nudges.max(1) as usize {
                continue;
            }
            let purpose = if task.plan_only
                || (task.requires_plan && task.plan_state != PlanState::Approved)
            {
                RunPurpose::Plan
            } else {
                RunPurpose::Work
            };
            let run = NewRun {
                id: FleetRunId::new(),
                task: task.id,
                harness,
                purpose,
                requested_by: "axle".into(),
                reason: REASON.into(),
                max_runtime_minutes: eff.fleet_max_runtime_minutes(),
                max_retries: eff.fleet_max_retries(),
                require_node,
                require_labels: labels.clone(),
                now,
                max_live: Some(max_live),
                unreserved_only: true,
            };
            // A refusal (this task's nodes at their limit, or taken meanwhile: a run, a
            // session reserved, a claim) moves on to the next task.
            if let Ok(r) = self.store.fleet_queue_run(&run).await? {
                queued += 1;
                if let Some(bus) = &self.events {
                    bus.emit(crate::events::Event::FleetHint {
                        fleet_hint: "run_queued".into(),
                        node: None,
                        run: Some(r.id),
                        task: None,
                        drain: None,
                    })
                    .await;
                }
            }
        }
        Ok(queued)
    }
}
