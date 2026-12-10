//! Phase 3, deployments: for each repo with merged tasks waiting for Deployed, its
//! deployment list, then for each new deployment created after the oldest waiting task
//! merged, oldest first (after the one last read still pending), its latest status. A
//! deployment counts once that status is
//! `success`: to the project's required environment (ASCII case ignored) the waiting tasks
//! its commit contains move to Deployed, with the tasks of a stored version its `ref` names;
//! another environment is handed over all the same and noted on its tasks. Earlier states are
//! read again next cycle and write nothing; `failure`, `error` and `inactive` never count.
//! Retries and ETags work as for releases (see `releases`), with the delivery id
//! `github:deployment:<id>`.

use time::OffsetDateTime;

use super::releases::{Gate, projects_sig, waiting_projects};
use super::{PollState, Poller, RepoWork, Run, fresh_key, hex};
use crate::delivery::github::api::{Deployment, DeploymentStatus};
use crate::delivery::github::budget::WorkKind;
use crate::delivery::github::client::Fetched;
use crate::delivery::github::contain::{Waiting, contained};
use crate::delivery::signal::{DeploySignal, TaskRef, check_environment, check_url, check_version};
use crate::domain::{ProjectDelivery, SignalSource};
use crate::store::InFlight;

/// The deployment list read (GitHub's newest first).
pub(super) const DEPLOYMENTS_PATH: &str = "/deployments?per_page=30";

/// A deployment's latest status, as phase 3 sees it.
enum Status {
    Success(Option<String>),
    /// `failure`, `error` or `inactive`: it never counts.
    Failed,
    /// Not settled yet (or no room to read it): read again next cycle.
    Pending,
}

impl Poller {
    pub(super) async fn deploy_work(
        &self,
        st: &mut PollState,
        run: &mut Run,
        w: &RepoWork,
        in_flight: &[InFlight],
    ) {
        let mut projects = waiting_projects(w, in_flight, &WorkKind::Deployments);
        // A project whose `deploy_stage` the engine owns is left to it.
        let mut owned = Vec::with_capacity(projects.len());
        for p in projects {
            match self
                .delivery
                .poller_acts(p.0.project_id, "deploy_stage")
                .await
            {
                Ok(true) => owned.push(p),
                Ok(false) => {}
                Err(e) => (self.log)(format!("cannot read settings: {e}")),
            }
        }
        projects = owned;
        if projects.is_empty() {
            return;
        }
        let sig = projects_sig(&projects);
        let Some((list, etag, key)) = self
            .stage_list::<Vec<Deployment>>(st, run, w, DEPLOYMENTS_PATH, &sig)
            .await
        else {
            return;
        };
        let mut done = true;
        for (d, waiting) in projects.iter_mut() {
            done &= self.deploys_for(st, run, w, d, waiting, &list).await;
            if run.stopped {
                return;
            }
        }
        self.stage_list_done(
            st,
            &w.repo,
            DEPLOYMENTS_PATH,
            &projects_sig(&projects),
            done,
            &key,
            etag,
        )
        .await;
    }

    /// Applies `d`'s new successful deployments from `list`, oldest first; `false` while one
    /// is pending or left to finish.
    async fn deploys_for(
        &self,
        st: &mut PollState,
        run: &mut Run,
        w: &RepoWork,
        d: &ProjectDelivery,
        waiting: &mut Vec<Waiting>,
        list: &[Deployment],
    ) -> bool {
        let Some(oldest) = waiting.iter().map(|x| x.merged_at).min() else {
            return true;
        };
        let mut eligible: Vec<(&Deployment, OffsetDateTime)> = list
            .iter()
            .filter(|x| hex(&x.sha) && check_environment(&x.environment).is_ok())
            .filter_map(|x| x.created().filter(|at| *at >= oldest).map(|at| (x, at)))
            .collect();
        eligible.sort_by_key(|(x, at)| (*at, x.id));
        // Go on after the deployment last read still pending (see `deploy_cursor`).
        if let Some(last) = st.stages.deploy_cursor.get(&w.repo.to_string())
            && let Some(i) = eligible.iter().position(|(x, _)| x.id == *last)
        {
            eligible.rotate_left(i + 1);
        }
        let mut done = true;
        for (dep, at) in eligible {
            let delivery_id = format!("github:deployment:{}", dep.id);
            match self.store.signal_seen(d.project_id, &delivery_id).await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(e) => {
                    (self.log)(format!("cannot read the delivery log: {e}"));
                    return false;
                }
            }
            let url = match self.deploy_status(st, run, w, dep.id).await {
                Status::Success(url) => url,
                Status::Failed => continue,
                Status::Pending => {
                    // A later deployment may already have succeeded: go on to it.
                    done = false;
                    continue;
                }
            };
            if !self
                .deploy_one(st, run, w, d, waiting, dep, at, url, delivery_id)
                .await
            {
                return false;
            }
        }
        done
    }

    /// The latest status of deployment `id`, read in full (once settled, remembered).
    async fn deploy_status(
        &self,
        st: &mut PollState,
        run: &mut Run,
        w: &RepoWork,
        id: i64,
    ) -> Status {
        let key = format!("{} {id}", w.repo);
        if let Some((state, url)) = st.stages.deploy_states.get(&key) {
            return if state == "success" {
                Status::Success(url.clone())
            } else {
                Status::Failed
            };
        }
        if run.left() == 0 {
            run.report.deferred += 1;
            return Status::Pending;
        }
        let path = format!("/deployments/{id}/statuses?per_page=1");
        st.fresh_next.insert(fresh_key(&w.repo, &path));
        let latest = match self
            .send::<Vec<DeploymentStatus>>(st, run, &w.repo, &w.projects, &path, true)
            .await
        {
            Some(Some(Fetched::Fresh { body, .. })) => body.into_iter().next(),
            // GitHub has no such deployment any more: it never counts.
            Some(None) => {
                st.stages
                    .deploy_states
                    .insert(key, ("missing".into(), None));
                return Status::Failed;
            }
            _ => return Status::Pending,
        };
        let Some(latest) = latest else {
            st.stages.deploy_cursor.insert(w.repo.to_string(), id);
            return Status::Pending;
        };
        let url = latest
            .url()
            .filter(|u| check_url(u).is_ok())
            .map(str::to_string);
        match latest.state.as_str() {
            "success" => {
                st.stages
                    .deploy_states
                    .insert(key, ("success".into(), url.clone()));
                Status::Success(url)
            }
            "failure" | "error" | "inactive" => {
                st.stages
                    .deploy_states
                    .insert(key, (latest.state.clone(), None));
                Status::Failed
            }
            _ => {
                st.stages.deploy_cursor.insert(w.repo.to_string(), id);
                Status::Pending
            }
        }
    }

    /// Checks `waiting` against one successful deployment and applies it; `true` once the
    /// deployment is done with.
    #[allow(clippy::too_many_arguments)]
    async fn deploy_one(
        &self,
        st: &mut PollState,
        run: &mut Run,
        w: &RepoWork,
        d: &ProjectDelivery,
        waiting: &mut Vec<Waiting>,
        dep: &Deployment,
        at: OffsetDateTime,
        url: Option<String>,
        delivery_id: String,
    ) -> bool {
        let sha = dep.sha.to_ascii_lowercase();
        let version = if check_version(&dep.ref_).is_ok() {
            dep.ref_.clone()
        } else {
            sha.clone()
        };
        let required = dep
            .environment
            .eq_ignore_ascii_case(&d.required_environment);
        // A stored version the ref names brings its own tasks: they need no compare.
        let versioned = match self.store.get_version(d.project_id, &version).await {
            Ok(v) => v.map(|v| v.task_ids).unwrap_or_default(),
            Err(e) => {
                (self.log)(format!("cannot read released versions: {e}"));
                return false;
            }
        };
        let checked_key = format!("{} {delivery_id}", d.project_id);
        let checked = st
            .stages
            .checked
            .get(&checked_key)
            .cloned()
            .unwrap_or_default();
        // Only the required environment is worth compares; another one is noted on the
        // tasks its version or exact commit names.
        let todo: Vec<Waiting> = if required {
            waiting
                .iter()
                .filter(|x| !versioned.contains(&x.task) && !checked.contains(&x.task))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let found = contained(
            &mut Gate {
                poller: self,
                st,
                run,
                repo: &w.repo,
                projects: &w.projects,
            },
            &todo,
            None,
            &sha,
            Some(at),
        )
        .await;
        st.stages
            .checked
            .entry(checked_key.clone())
            .or_default()
            .extend(found.not_contained.iter().copied());
        let complete = found.deferred.is_empty();
        if found.contained.is_empty() && !complete {
            return false;
        }
        let signal = DeploySignal {
            project: d.project_id,
            environment: dep.environment.clone(),
            version,
            sha: Some(sha),
            url,
            tasks: found.contained.iter().map(|t| TaskRef::Id(*t)).collect(),
            source: SignalSource::Github,
            delivery_id: complete.then_some(delivery_id),
        };
        if !self.applied(self.delivery.apply_deploy(signal).await) {
            return false;
        }
        if required {
            waiting.retain(|x| !found.contained.contains(&x.task) && !versioned.contains(&x.task));
        }
        if complete {
            st.stages.checked.remove(&checked_key);
        }
        complete
    }
}
