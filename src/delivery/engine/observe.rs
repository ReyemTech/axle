//! The observer: turns one claimed work item into stored PR snapshots. It reads through a
//! `Forge` and writes only `pr_snapshots`; the queue row is finished by `drain`.

use std::collections::HashSet;
use std::sync::Arc;

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::forge::{Forge, KnownHead, KnownHeads, ObserveError};
use super::model::{CrState, PrSnapshot};
use super::queue::{WORK_LEASE, retry_at, work_target};
use crate::clock::Clock;
use crate::delivery::github::poller::LogSink;
use crate::delivery::links::RepoRef;
use crate::store::{EngineWork, SnapshotWrite, Store, StoreError, WorkEnd};

#[derive(Debug, thiserror::Error)]
pub enum ItemError {
    #[error(transparent)]
    Observe(ObserveError),
    #[error(transparent)]
    Store(StoreError),
    #[error("unknown forge `{0}`")]
    UnknownForge(String),
}

impl ItemError {
    fn class(&self) -> &'static str {
        match self {
            Self::Observe(e) => e.class(),
            Self::Store(_) => "store",
            Self::UnknownForge(_) => "unknown_forge",
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ItemReport {
    /// Snapshots written (a stale one the store refused does not count).
    pub written: usize,
    /// PRs read one by one because they were linked but not open.
    pub observed_one: usize,
    /// Linked PRs the forge no longer shows (`NotFound`, e.g. after a repository transfer),
    /// skipped without failing the item.
    pub linked_missing: usize,
    pub truncated: bool,
}

pub struct Observer {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    forge: Arc<dyn Forge>,
    log: LogSink,
}

/// `owner/name` lowercased the way the old poller reads it; the raw text when it does not parse.
fn norm(path: &str) -> String {
    RepoRef::parse(path).map_or_else(|| path.to_string(), |r| r.to_string())
}

fn known_of(s: &crate::store::StoredSnapshot) -> KnownHead {
    KnownHead {
        head_sha: s.head_sha.clone(),
        target_branch: s
            .snapshot
            .pointer("/change/target_branch")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        patch_hash: s.patch_hash.clone(),
        patch_failed_at: s
            .snapshot
            .pointer("/change/patch_failed_at")
            .and_then(|v| v.as_str())
            .and_then(|t| OffsetDateTime::parse(t, &Rfc3339).ok()),
    }
}

impl Observer {
    pub fn new(
        store: Arc<dyn Store>,
        clock: Arc<dyn Clock>,
        forge: Arc<dyn Forge>,
        log: LogSink,
    ) -> Self {
        Self {
            store,
            clock,
            forge,
            log,
        }
    }

    async fn upsert(&self, snap: &PrSnapshot) -> Result<bool, ItemError> {
        let key = snap.key();
        let value =
            serde_json::to_value(snap).map_err(|_| ItemError::Observe(ObserveError::Decode))?;
        self.store
            .upsert_pr_snapshot(&SnapshotWrite {
                key: &key,
                head_sha: &snap.change.head_sha,
                base_sha: &snap.change.base_sha,
                state: snap.change.state.as_str(),
                draft: snap.change.draft,
                ci: snap.checks.rollup.as_str(),
                merge_state: snap.change.merge_state.as_str(),
                patch_hash: snap.change.patch_hash.as_deref(),
                snapshot: &value,
                credential: &snap.observed_with,
                taken_at: snap.taken_at,
            })
            .await
            .map_err(ItemError::Store)
    }

    /// Repo item: known heads, `observe_repo`, then one-by-one reads of in-flight linked PRs
    /// of this repo that are not open and not already stored merged or closed. PR item:
    /// `observe_one`, written only when it succeeds.
    ///
    /// A repo item stores what it finished before a later read can fail it: a pass stopped
    /// part-way (`RepoObservation::stopped`) stores the PRs it finished, then fails; a full
    /// pass stores its open PRs before the linked reads start, and each linked PR is stored
    /// as soon as it is read. A linked PR the forge no longer shows (`NotFound`) is logged
    /// and skipped; any other linked read error fails the item after all that is stored, so
    /// the retry does not lose it.
    pub async fn run(&self, work: &EngineWork) -> Result<ItemReport, ItemError> {
        let Some((repo, pr)) = work_target(work) else {
            return Err(ItemError::UnknownForge(work.key.forge.clone()));
        };
        let mut report = ItemReport::default();
        let mut snaps: Vec<PrSnapshot> = Vec::new();
        let stored = self
            .store
            .repo_pr_snapshots(&work.key.forge, &repo.host, &repo.path)
            .await
            .map_err(ItemError::Store)?;
        match pr {
            Some(number) => {
                let known = stored.iter().find(|s| s.key.number == number).map(known_of);
                report.observed_one += 1;
                if let Some(s) = self
                    .forge
                    .observe_one(&repo, number, known.as_ref())
                    .await
                    .map_err(ItemError::Observe)?
                {
                    snaps.push(s);
                }
            }
            None => {
                let known: KnownHeads =
                    stored.iter().map(|s| (s.key.number, known_of(s))).collect();
                let obs = self
                    .forge
                    .observe_repo(&repo, &known)
                    .await
                    .map_err(ItemError::Observe)?;
                if let Some(e) = obs.stopped {
                    for s in &obs.snapshots {
                        self.upsert(s).await?;
                    }
                    return Err(ItemError::Observe(e));
                }
                report.truncated = obs.truncated;
                if obs.truncated {
                    (self.log)(format!(
                        "engine: observe {}/{}: truncated at {} PRs",
                        repo.host,
                        repo.path,
                        obs.snapshots.len()
                    ));
                }
                let open: HashSet<i64> = obs.snapshots.iter().map(|s| s.change.number).collect();
                for s in &obs.snapshots {
                    if self.upsert(s).await? {
                        report.written += 1;
                    }
                }
                let repo_norm = norm(&repo.path);
                let mut wanted: Vec<i64> = Vec::new();
                for f in self
                    .store
                    .delivery_in_flight()
                    .await
                    .map_err(ItemError::Store)?
                {
                    let Some(n) = f.pr.number else { continue };
                    if norm(&f.pr.repo) != repo_norm || open.contains(&n) || wanted.contains(&n) {
                        continue;
                    }
                    let done = stored.iter().find(|s| s.key.number == n).is_some_and(|s| {
                        s.state == CrState::Merged.as_str() || s.state == CrState::Closed.as_str()
                    });
                    if !done {
                        wanted.push(n);
                    }
                }
                for n in wanted {
                    let known = stored.iter().find(|s| s.key.number == n).map(known_of);
                    report.observed_one += 1;
                    match self.forge.observe_one(&repo, n, known.as_ref()).await {
                        Ok(Some(s)) => {
                            if self.upsert(&s).await? {
                                report.written += 1;
                            }
                        }
                        Ok(None) => {}
                        Err(ObserveError::NotFound) => {
                            report.linked_missing += 1;
                            (self.log)(format!(
                                "engine: observe {}/{}: linked PR #{n} not found, skipped",
                                repo.host, repo.path
                            ));
                        }
                        Err(e) => return Err(ItemError::Observe(e)),
                    }
                }
            }
        }
        for s in &snaps {
            if self.upsert(s).await? {
                report.written += 1;
            }
        }
        Ok(report)
    }

    async fn run_and_finish(&self, work: EngineWork, reconcile: time::Duration) -> bool {
        let result = self.run(&work).await;
        let now = self.clock.now();
        let Some(token) = work.lease_token else {
            (self.log)(format!(
                "engine: observe {}/{}: claimed item has no lease token",
                work.key.host, work.key.repo_path
            ));
            return false;
        };
        let ok = result.is_ok();
        let finished = match result {
            Ok(_) => {
                self.store
                    .finish_engine_work(work.id, token, WorkEnd::Done, now)
                    .await
            }
            Err(e) => {
                let class = e.class();
                let message = e.to_string();
                let not_before = match &e {
                    ItemError::Observe(o) => retry_at(o, work.attempts, now, reconcile),
                    ItemError::UnknownForge(_) => {
                        retry_at(&ObserveError::NotFound, work.attempts, now, reconcile)
                    }
                    ItemError::Store(_) => retry_at(
                        &ObserveError::Transient(String::new()),
                        work.attempts,
                        now,
                        reconcile,
                    ),
                };
                (self.log)(format!(
                    "engine: observe {}/{}: {class}: {message}",
                    work.key.host, work.key.repo_path
                ));
                self.store
                    .finish_engine_work(
                        work.id,
                        token,
                        WorkEnd::Retry {
                            not_before,
                            error_class: class,
                            error: &message,
                        },
                        now,
                    )
                    .await
            }
        };
        if let Err(e) = finished {
            (self.log)(format!(
                "engine: observe {}/{}: store: {e}",
                work.key.host, work.key.repo_path
            ));
        }
        ok
    }

    /// Claims due items and runs them, up to `parallel` at once. Returns (finished, failed).
    pub async fn drain(&self, parallel: usize, reconcile: time::Duration) -> (usize, usize) {
        let parallel = parallel.max(1);
        let mut running = FuturesUnordered::new();
        let mut results: Vec<bool> = Vec::new();
        let mut more = true;
        loop {
            while more && running.len() < parallel {
                match self
                    .store
                    .claim_engine_work(self.clock.now(), WORK_LEASE)
                    .await
                {
                    Ok(Some(w)) => running.push(self.run_and_finish(w, reconcile)),
                    Ok(None) => more = false,
                    Err(e) => {
                        (self.log)(format!("engine: observe: store: {e}"));
                        more = false;
                    }
                }
            }
            match running.next().await {
                Some(ok) => results.push(ok),
                None => break,
            }
        }
        let failed = results.iter().filter(|ok| !**ok).count();
        (results.len() - failed, failed)
    }
}
