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
use crate::settings::Effective;
use crate::shared::links::is_github_key;
use crate::store::{
    NewRun, NodeStatus, QueueRefusal, RunFilter, RunPurpose, StoreResult, placeable,
};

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
        let harness = eff.fleet_default_harness();
        let (node, labels) = (eff.fleet_node(), eff.fleet_labels());
        // Nodes the project's placement admits that can take the harness now, kept by the
        // subscription gate on the node's own account readings (a `local` credential is the
        // machine's login), fail-open as for sessions.
        let mut nodes = Vec::new();
        for n in self.store.fleet_nodes().await? {
            let offers = n.harnesses.iter().any(|h| {
                h.name == harness
                    && h.signed_in()
                    && crate::shared::fleet::version_accepted(&h.name, &h.version)
            });
            if n.status != NodeStatus::Active
                || !n.online(now)
                || !offers
                || !placeable(&n, node.as_deref(), &labels)
            {
                continue;
            }
            let rows: Vec<_> = self
                .store
                .account_limits(Some(&n.name))
                .await?
                .into_iter()
                .filter(|l| l.key.harness == harness)
                .collect();
            nodes.push(Candidate {
                headroom: capacity::headroom_of(&rows, now),
                item: n.capacity,
            });
        }
        let nodes = capacity::gate(nodes, status.limit_percent, WakeTrigger::AutonomyPickup);
        // Never reserve more tasks than the kept nodes can start: a run past their capacity
        // would keep its task from a session that comes online later.
        let live = self
            .store
            .fleet_runs(&RunFilter {
                task: None,
                live_only: true,
                unsettled: false,
                ended_only: false,
                limit: 1000,
            })
            .await?
            .len();
        let total: usize = nodes.iter().map(|c| c.item as usize).sum();
        let mut free = total.saturating_sub(live);
        if free == 0 {
            return Ok(0);
        }
        let limit = self.lifecycle.fleet_limits(Some(project.id));
        let a = eff.autonomy();
        let today = self.today_starts();
        let mut queued = 0;
        for task in left {
            if free == 0 {
                break;
            }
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
                harness: harness.clone(),
                purpose,
                requested_by: "axle".into(),
                reason: REASON.into(),
                max_runtime_minutes: eff.fleet_max_runtime_minutes(),
                max_retries: eff.fleet_max_retries(),
                require_node: node.clone(),
                require_labels: labels.clone(),
                now,
                max_live: limit.max_concurrent_runs,
                unreserved_only: true,
            };
            match self.store.fleet_queue_run(&run).await? {
                Ok(r) => {
                    queued += 1;
                    free -= 1;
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
                Err(QueueRefusal::Limit(_)) => break,
                // Taken meanwhile (a run, a session reserved, a claim): the next task.
                Err(_) => {}
            }
        }
        Ok(queued)
    }
}
