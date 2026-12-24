//! The observer: turns one claimed work item into stored PR snapshots. It reads through a
//! `Forge` and writes only `pr_snapshots`; `drain` finishes the queue row and then logs the
//! item in `engine_observations` (one row per finished lease).

use std::collections::HashSet;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures_util::stream::FuturesUnordered;
use futures_util::{FutureExt, StreamExt};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::compare::SETTLED_FOLLOW;
use super::decide::auto_complete::{Landed, landing_commit, needs_landing_check, parent_chain};
use super::extend::{EXTENSION_TIMEOUT, ObserverExtensions, apply};
use super::forge::{
    Forge, KnownHead, KnownHeads, ListedFiles, ObserveError, ReleaseList, StackList,
};
use super::log::LogSink;
use super::model::{
    CrState, DeliveryView, DeployState, LandedVia, LandingView, PrSnapshot, SnapField,
    StackMembership, StackView,
};
use super::queue::{WORK_LEASE, retry_at, work_target};
use crate::clock::Clock;
use crate::delivery::links::RepoRef;
use crate::domain::{DeliveryStage, DeploySource, PrState, ReleaseSource};
use crate::store::{
    EngineWork, InFlight, NewEngineObservation, ObserveOutcome, Store, StoreError, StoredSnapshot,
    WorkEnd,
};

#[derive(Debug, thiserror::Error)]
pub enum ItemError {
    #[error(transparent)]
    Observe(ObserveError),
    #[error(transparent)]
    Store(StoreError),
    #[error("unknown forge `{0}`")]
    UnknownForge(String),
    /// The item panicked; caught, so the drain and the projection go on.
    #[error("panicked: {0}")]
    Panic(String),
}

impl ItemError {
    fn class(&self) -> &'static str {
        match self {
            Self::Observe(e) => e.class(),
            Self::Store(_) => "store",
            Self::UnknownForge(_) => "unknown_forge",
            Self::Panic(_) => "panic",
        }
    }
}

/// Compares one item may send for release and deploy containment.
pub const MAX_COMPARES: usize = 10;

/// Merged PRs one item may check for landing on the default branch (`refresh_landing`);
/// each check is up to two reads. The rest wait for a later item.
pub const MAX_LANDING_CHECKS: usize = 10;
/// How long a landing check that did not find the PR landed is kept before it is read again.
pub const LANDING_RECHECK: time::Duration = time::Duration::minutes(1);
/// A PR merged longer ago than this is not checked for landing any more: whatever it shows
/// then is final.
pub const LANDING_MAX_AGE: time::Duration = time::Duration::days(14);
/// How long a PR the forge answered "not found" for (`Store::mark_pr_gone`) is left unread
/// by the reconcile before it is read once more. A webhook naming it, an owner's Recheck or
/// a task change reads it at once.
// shortcut: `pr_gone` rows are not pruned (one per linked PR found gone, so few); add them
// to `prune_engine_log` if they ever pile up.
pub const GONE_RECHECK: time::Duration = time::Duration::hours(24);

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ItemReport {
    /// Snapshots the forge returned (the open read plus one-by-one reads), before the
    /// store's stale check.
    pub read: usize,
    /// Snapshots written (a stale one the store refused does not count).
    pub written: usize,
    /// PRs read one by one because they were linked but not open.
    pub observed_one: usize,
    /// Linked PRs the forge no longer shows, skipped without failing the item: the PR is
    /// gone (marked, `Store::mark_pr_gone`) or its repository is (`NotFound`, e.g. after a
    /// transfer).
    pub linked_missing: usize,
    /// PRs not read because they are marked gone and the mark is younger than
    /// `GONE_RECHECK`.
    pub gone_skipped: usize,
    pub truncated: bool,
}

pub struct Observer {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    forge: Arc<dyn Forge>,
    extensions: ObserverExtensions,
    extension_timeout: std::time::Duration,
    /// Writes Axle's PR rows from each stored snapshot; `None`: snapshots only.
    projector: Option<Arc<super::project::Projector>>,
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
        files: listed_files(s),
    }
}

/// The forge's file list `s` holds for its own head (`ChangeRequest::files_listed`); `None`
/// when it holds only a query's first page, or names another head than the row's.
fn listed_files(s: &crate::store::StoredSnapshot) -> Option<ListedFiles> {
    let change = s.snapshot.get("change")?;
    let listed = change
        .get("files_listed")
        .and_then(serde_json::Value::as_bool);
    let head = change.get("head_sha").and_then(serde_json::Value::as_str);
    if listed != Some(true) || head != Some(s.head_sha.as_str()) {
        return None;
    }
    let files = serde_json::from_value(change.get("files")?.clone()).ok()?;
    let complete = change
        .get("files_complete")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let hunks = change
        .get("hunks")
        .and_then(|h| serde_json::from_value(h.clone()).ok());
    Some(ListedFiles {
        files,
        complete,
        hunks,
    })
}

/// Keeps the landing view (`LandingView`) a stored snapshot of the same PR holds on each of
/// `snaps` read now from the forge (which never sets one), while it still describes it (the
/// same merge commit and default branch). `stored` is one repository's rows, so the number
/// is the key.
pub(crate) fn carry_landing(snaps: &mut [PrSnapshot], stored: &[StoredSnapshot]) {
    for s in snaps.iter_mut().filter(|s| s.landing.is_none()) {
        let view = stored
            .iter()
            .find(|r| r.key.number == s.change.number)
            .and_then(|r| r.snapshot.get("landing"))
            .and_then(|v| serde_json::from_value::<LandingView>(v.clone()).ok());
        if let Some(v) = view.filter(|v| v.describes(s)) {
            s.landing = Some(v);
        }
    }
}

/// Sets the stack view of each of `snaps` from the repository's stack list read at `now`:
/// its membership, or none when the list is complete. A PR an incomplete list does not name
/// gets no view here (`carry_stack` may keep the stored one).
pub(crate) fn apply_stacks(snaps: &mut [PrSnapshot], list: &StackList, now: OffsetDateTime) {
    for s in snaps.iter_mut() {
        let membership = StackMembership::find(
            list.stacks
                .iter()
                .map(|x| (x.number, x.open, x.members.as_slice())),
            s.change.number,
        );
        if membership.is_some() || list.complete {
            s.stack = Some(StackView {
                read_at: now,
                membership,
                since: Some(now),
            });
        }
    }
}

/// Carries the stored view's `since` onto each of `snaps` whose new stack view shows the
/// same membership as the stored snapshot's: the membership has not changed since then.
pub(crate) fn keep_stack_since(snaps: &mut [PrSnapshot], stored: &[StoredSnapshot]) {
    for s in snaps.iter_mut() {
        let Some(view) = s.stack.as_mut() else {
            continue;
        };
        let old = stored
            .iter()
            .find(|r| r.key.number == s.change.number)
            .and_then(|r| r.snapshot.get("stack"))
            .and_then(|v| serde_json::from_value::<StackView>(v.clone()).ok());
        if let Some(old) = old
            && old.membership == view.membership
        {
            view.since = Some(old.since());
        }
    }
}

/// Keeps the stack view a stored snapshot of the same PR holds on each of `snaps` that has
/// none (a PR item reads no stack list; a repository pass whose list read failed or was cut
/// short). Its `read_at` says how old it is.
pub(crate) fn carry_stack(snaps: &mut [PrSnapshot], stored: &[StoredSnapshot]) {
    for s in snaps.iter_mut().filter(|s| s.stack.is_none()) {
        s.stack = stored
            .iter()
            .find(|r| r.key.number == s.change.number)
            .and_then(|r| r.snapshot.get("stack"))
            .and_then(|v| serde_json::from_value::<StackView>(v.clone()).ok());
    }
}

/// Keeps the stored snapshot's delivery, landing and stack views on each of `snaps` a PR
/// item read and that has none of its own: `observe_one` reads no releases, deployments,
/// landing or stack list, which only a repository pass does. A carried field keeps its
/// stored freshness stamp and stale mark, not this read's: it is no newer than the read
/// that wrote it.
pub(crate) fn carry_repo_pass(snaps: &mut [PrSnapshot], stored: &[StoredSnapshot]) {
    let missing: Vec<[bool; 3]> = snaps
        .iter()
        .map(|s| [s.delivery.is_none(), s.landing.is_none(), s.stack.is_none()])
        .collect();
    carry_landing(snaps, stored);
    carry_stack(snaps, stored);
    for (s, missing) in snaps.iter_mut().zip(missing) {
        let Some(row) = stored.iter().find(|r| r.key.number == s.change.number) else {
            continue;
        };
        let old = PrSnapshot::from_stored(row).ok();
        // Compared for the stored merge commit: carried only while it is still this PR's.
        if s.delivery.is_none() {
            s.delivery = old
                .as_ref()
                .filter(|o| o.change.merge_commit_sha == s.change.merge_commit_sha)
                .and_then(|o| o.delivery.clone());
        }
        let carried = [
            (SnapField::Delivery, s.delivery.is_some()),
            (SnapField::Landing, s.landing.is_some()),
            (SnapField::Stack, s.stack.is_some()),
        ];
        for ((f, has), was_missing) in carried.into_iter().zip(missing) {
            if was_missing && has {
                let at = old.as_ref().map_or(row.taken_at, |o| o.fresh_at(f));
                s.fresh.insert(f, at);
                if old.as_ref().is_some_and(|o| o.stale.contains(f)) {
                    s.stale.insert(f);
                }
            }
        }
    }
}

/// Of the PRs that merged a branch into the default branch, the one that took a PR merged
/// at `merged_at` there: the first merged at or after it, else the latest (which then shows
/// only that the branch was merged before).
fn pick_via(all: Vec<LandedVia>, merged_at: Option<OffsetDateTime>) -> Option<LandedVia> {
    let after = |p: &LandedVia| match (p.merged_at, merged_at) {
        (Some(theirs), Some(mine)) => theirs >= mine,
        _ => true,
    };
    let first_after = all
        .iter()
        .filter(|p| after(p))
        .min_by_key(|p| (p.merged_at, p.number))
        .cloned();
    first_after.or_else(|| all.into_iter().max_by_key(|p| (p.merged_at, p.number)))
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
            extensions: Vec::new(),
            extension_timeout: EXTENSION_TIMEOUT,
            projector: None,
            log,
        }
    }

    /// Projects every stored snapshot into Axle's PR rows with `projector`.
    pub fn with_projector(mut self, projector: Arc<super::project::Projector>) -> Self {
        self.projector = Some(projector);
        self
    }

    /// The fallback match over the repo's recently updated PRs (with a projector only). A
    /// failed read or link is logged: it never holds back the snapshots.
    async fn link_recent(&self, repo: &super::model::ForgeRepo) {
        let Some(p) = &self.projector else { return };
        match self.forge.recent_changes(repo).await {
            Ok(Some(recent)) => {
                if let Err(e) = p.link_recent(repo, &recent).await {
                    (self.log)(format!(
                        "engine: fallback match {}/{}: {e}",
                        repo.host, repo.path
                    ));
                }
            }
            Ok(None) => {}
            Err(e) => (self.log)(format!(
                "engine: recent PRs {}/{}: {}: {e}",
                repo.host,
                repo.path,
                e.class()
            )),
        }
    }

    /// The repository's stack list, once per repository pass. A failed read is logged and
    /// never holds back the snapshots (they carry their stored stack view instead).
    async fn read_stacks(&self, repo: &super::model::ForgeRepo) -> Option<StackList> {
        match self.forge.stacks(repo).await {
            Ok(list) => list,
            Err(e) => {
                (self.log)(format!(
                    "engine: stacks {}/{}: {}: {e}",
                    repo.host,
                    repo.path,
                    e.class()
                ));
                None
            }
        }
    }

    /// Stores `snap` and, when the store took it, projects it into its PR row. A projection
    /// failure is logged and never fails the item: the next observation writes it again.
    async fn store_and_project(
        &self,
        snap: &PrSnapshot,
        stored: &[StoredSnapshot],
    ) -> Result<bool, ItemError> {
        if !self.upsert(snap).await? {
            return Ok(false);
        }
        self.project_one(snap, stored).await;
        Ok(true)
    }

    /// Projects the repo item's snapshots, merged and closed ones first (a stacked child
    /// read in the same pass then sees its parent's merge on the rows), then records the
    /// cross-task stack parents. `cached` are stored merged or closed snapshots not read
    /// again whose linked row is still open (linked after the PR closed, or a projection
    /// that failed): they are projected first, like the terminal ones read now.
    async fn project_all(
        &self,
        repo: &super::model::ForgeRepo,
        snaps: &[PrSnapshot],
        cached: &[PrSnapshot],
        stored: &[StoredSnapshot],
    ) {
        let Some(p) = &self.projector else { return };
        let mut order: Vec<&PrSnapshot> = cached.iter().chain(snaps).collect();
        order.sort_by_key(|s| s.change.state == CrState::Open);

        // GitHub returns open PRs newest-first. Project open stack bases before their
        // descendants so a descendant's restack check sees the base head from this batch.
        let open_at = order
            .iter()
            .position(|s| s.change.state == CrState::Open)
            .unwrap_or(order.len());
        let mut pending = order.split_off(open_at);
        while !pending.is_empty() {
            let ready = pending.iter().position(|snap| {
                !pending.iter().any(|base| {
                    base.repo == snap.repo
                        && base.change.state == CrState::Open
                        && base.change.number != snap.change.number
                        && base.change.source_branch == snap.change.target_branch
                })
            });
            let Some(ready) = ready else {
                // A malformed or cyclic branch graph has no usable topological order; keep
                // the forge order for the remaining snapshots and let projection retry.
                order.append(&mut pending);
                break;
            };
            order.push(pending.remove(ready));
        }
        for s in order {
            self.project_one(s, stored).await;
        }
        if let Err(e) = p.sync_stack_parents(repo, snaps).await {
            (self.log)(format!(
                "engine: stack parents {}/{}: {e}",
                repo.host, repo.path
            ));
        }
    }

    /// Projects the newest stored snapshot of `snap`'s PR (`stored`: what the item started
    /// from, for the previous head). Logged on failure.
    async fn project_one(&self, snap: &PrSnapshot, stored: &[StoredSnapshot]) {
        let Some(p) = &self.projector else { return };
        let previous = stored
            .iter()
            .find(|s| s.key.number == snap.change.number)
            .and_then(|s| PrSnapshot::from_stored(s).ok());
        // The newest stored snapshot, not this one: two items observing the same PR at once
        // (a webhook's and a reconcile's) then both write the newest.
        let latest = match self.store.pr_snapshot(&snap.key()).await {
            Ok(row) => row.and_then(|r| PrSnapshot::from_stored(&r).ok()),
            Err(e) => {
                (self.log)(format!(
                    "engine: project {}#{}: {e}",
                    snap.repo.path, snap.change.number
                ));
                return;
            }
        };
        if let Err(e) = p
            .project(latest.as_ref().unwrap_or(snap), previous.as_ref())
            .await
        {
            (self.log)(format!(
                "engine: project {}#{}: {e}",
                snap.repo.path, snap.change.number
            ));
        }
    }

    /// Runs `extensions` on every observed PR before it is stored.
    pub fn with_extensions(mut self, extensions: ObserverExtensions) -> Self {
        self.extensions = extensions;
        self
    }

    /// Bounds each extension call by `timeout` instead of `EXTENSION_TIMEOUT`.
    pub fn with_extension_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.extension_timeout = timeout;
        self
    }

    /// Runs the extensions on `snaps`, logging failures (they never fail the item).
    async fn extend(&self, snaps: &mut [PrSnapshot]) {
        for (key, class) in apply(&self.extensions, snaps, self.extension_timeout).await {
            (self.log)(format!("engine: observer extension `{key}`: {class}"));
        }
    }

    /// Marks `number` of `repo` gone: a read started at `started` found no such PR.
    async fn mark_gone(
        &self,
        repo: &super::model::ForgeRepo,
        number: i64,
        started: OffsetDateTime,
    ) -> Result<(), ItemError> {
        self.store
            .mark_pr_gone(&repo.key(number), started)
            .await
            .map_err(ItemError::Store)
    }

    /// Clears the gone marks of `repo`'s PRs a stored snapshot is as new as: run after
    /// storing reads, when something is marked (`gone`) or this item read a PR whose mark an
    /// older read may have written meanwhile (`read`).
    async fn found_again(
        &self,
        repo: &super::model::ForgeRepo,
        gone: &[(i64, OffsetDateTime)],
        read: bool,
    ) -> Result<(), ItemError> {
        if gone.is_empty() && !read {
            return Ok(());
        }
        self.store
            .clear_found_prs(repo.forge.as_str(), &repo.host, &repo.path)
            .await
            .map(|_| ())
            .map_err(ItemError::Store)
    }

    /// Stores `snap`, a full read, unless the stored row was taken later. A stored row is
    /// replaced under its revision (a compare-and-swap) after `patch::rebase`: webhook
    /// patches received after the read started are applied again on top of it, and the
    /// ones before it are judged for the drift counters. With no stored row it is inserted
    /// only while there still is none. After `patch::CAS_TRIES` lost writes the item fails
    /// as transient and is retried, so a patch is never written over.
    async fn upsert(&self, snap: &PrSnapshot) -> Result<bool, ItemError> {
        use super::patch::ReadStored;
        match super::patch::store_read(
            &*self.store,
            snap,
            super::source::current().as_ref(),
            self.clock.now(),
        )
        .await
        .map_err(ItemError::Store)?
        {
            ReadStored::Stored => Ok(true),
            ReadStored::Older => Ok(false),
            ReadStored::Contended => Err(ItemError::Observe(ObserveError::Transient(format!(
                "PR #{}'s snapshot kept changing while it was written",
                snap.change.number
            )))),
        }
    }

    /// Repo item: known heads, `observe_repo`, then one-by-one reads of in-flight (or
    /// recently settled, `SETTLED_FOLLOW`) linked PRs of this repo that are not open and not
    /// already stored merged or closed, then where linked merged PRs went (releases and
    /// deployments). PR item: `observe_one`, written only when it succeeds. Observer
    /// extensions run on every PR before it is stored.
    ///
    /// A repo item stores what it finished before a later read can fail it: a pass stopped
    /// part-way (`RepoObservation::stopped`) stores the PRs it finished, then fails; a full
    /// pass stores its open PRs before the linked reads start, and each linked PR is stored
    /// as soon as it is read. A linked PR the repository no longer has (`observe_one`
    /// answers `None`) is marked gone (`Store::mark_pr_gone`); one whose repository the
    /// forge no longer shows (`NotFound`, e.g. after a transfer) is logged and skipped; any
    /// other linked read error fails the item after all that is stored, so the retry does
    /// not lose it. A PR item whose PR the repository no longer has is marked gone and
    /// finishes. A PR marked gone less than `GONE_RECHECK` ago is not
    /// read by the reconcile (a webhook naming it, a Recheck or a task change still reads
    /// it); a read that finds it clears the mark. If storing a pass's open PRs fails, the
    /// forge's rotation cursor is put back (`Forge::rewind`), so those pages are read again.
    /// The delivery read comes last and stores what it found on top of the PRs already
    /// stored.
    pub async fn run(&self, work: &EngineWork) -> Result<ItemReport, ItemError> {
        let mut report = ItemReport::default();
        self.run_into(work, &mut report).await.map(|()| report)
    }

    /// `run`, filling `report` as it goes, so a failed item still says what it read and
    /// wrote before it stopped.
    async fn run_into(&self, work: &EngineWork, report: &mut ItemReport) -> Result<(), ItemError> {
        let Some((repo, pr)) = work_target(work) else {
            return Err(ItemError::UnknownForge(work.key.forge.clone()));
        };
        let mut snaps: Vec<PrSnapshot> = Vec::new();
        let stored = self
            .store
            .repo_pr_snapshots(&work.key.forge, &repo.host, &repo.path)
            .await
            .map_err(ItemError::Store)?;
        let gone = self
            .store
            .repo_prs_gone(&work.key.forge, &repo.host, &repo.path)
            .await
            .map_err(ItemError::Store)?;
        let now = self.clock.now();
        // A webhook naming the PR, an owner's Recheck or a task change reads a gone PR anyway.
        let asked = match work.origin {
            crate::store::WorkOrigin::Manual | crate::store::WorkOrigin::Rule => true,
            crate::store::WorkOrigin::Webhook => pr.is_some(),
            crate::store::WorkOrigin::Reconcile => false,
        };
        let resting = |n: i64| {
            !asked
                && gone
                    .iter()
                    .any(|(g, at)| *g == n && now - *at < GONE_RECHECK)
        };
        match pr {
            Some(number) => {
                if resting(number) {
                    report.gone_skipped += 1;
                    return Ok(());
                }
                let known = stored.iter().find(|s| s.key.number == number).map(known_of);
                report.observed_one += 1;
                let started = self.clock.now();
                match self
                    .forge
                    .observe_one(&repo, number, known.as_ref())
                    .await
                    .map_err(ItemError::Observe)?
                {
                    Some(s) => {
                        report.read += 1;
                        snaps.push(s);
                    }
                    None => {
                        (self.log)(format!(
                            "engine: observe {}/{}: PR #{number} not found, marked gone",
                            repo.host, repo.path
                        ));
                        return self.mark_gone(&repo, number, started).await;
                    }
                }
                carry_repo_pass(&mut snaps, &stored);
            }
            None => {
                let known: KnownHeads =
                    stored.iter().map(|s| (s.key.number, known_of(s))).collect();
                let obs = self
                    .forge
                    .observe_repo(&repo, &known)
                    .await
                    .map_err(ItemError::Observe)?;
                report.read += obs.snapshots.len();
                if let Some(e) = obs.stopped {
                    let mut finished = obs.snapshots;
                    carry_stack(&mut finished, &stored);
                    self.extend(&mut finished).await;
                    let kept: Result<(), ItemError> = async {
                        for s in &finished {
                            if self.store_and_project(s, &stored).await? {
                                report.written += 1;
                            }
                        }
                        self.found_again(&repo, &gone, !finished.is_empty()).await
                    }
                    .await;
                    if kept.is_err() {
                        self.forge.rewind(&repo);
                    }
                    kept?;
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
                snaps = obs.snapshots;
                // One stack list read per repository pass covers its open PRs and the
                // linked ones read below (the list holds merged stacks too).
                // Secondary reads (stacks, recent changes, linked one-by-one reads, landing,
                // releases and deployments) are background: they stop at the reserve.
                let stacks = super::source::background(self.read_stacks(&repo)).await;
                let stacks_at = self.clock.now();
                if let Some(list) = &stacks {
                    apply_stacks(&mut snaps, list, stacks_at);
                    keep_stack_since(&mut snaps, &stored);
                }
                carry_stack(&mut snaps, &stored);
                self.extend(&mut snaps).await;
                let kept: Result<(), ItemError> = async {
                    for s in &snaps {
                        if self.upsert(s).await? {
                            report.written += 1;
                        }
                    }
                    self.found_again(&repo, &gone, !snaps.is_empty()).await
                }
                .await;
                if kept.is_err() {
                    self.forge.rewind(&repo);
                }
                kept?;
                // Stored merged or closed snapshots of linked rows still open: projected
                // with the rest, never read again.
                let mut cached: Vec<PrSnapshot> = Vec::new();
                // What is stored is projected whether the rest of the item succeeds or
                // fails (a linked read, a store error after the upserts): the retry finds
                // these heads already stored and would not project them again.
                // A panic in the rest is caught too, so what was stored is still projected.
                let rest = AssertUnwindSafe(Box::pin(super::source::background(async {
                    // The fallback match links unreported PRs before the linked set is read, so
                    // a PR linked now is observed in this same item.
                    self.link_recent(&repo).await;
                    let repo_norm = norm(&repo.path);
                    let mut wanted: Vec<i64> = Vec::new();
                    let mut linked: Vec<InFlight> = self
                        .store
                        .delivery_in_flight()
                        .await
                        .map_err(ItemError::Store)?;
                    // Tasks that just left the in-flight set: their merge is still compared.
                    linked.extend(
                        self.store
                            .delivery_settled(self.clock.now() - SETTLED_FOLLOW)
                            .await
                            .map_err(ItemError::Store)?,
                    );
                    for f in &linked {
                        let Some(n) = f.pr.number else { continue };
                        if norm(&f.pr.repo) != repo_norm || open.contains(&n) || wanted.contains(&n)
                        {
                            continue;
                        }
                        let done = stored.iter().find(|s| s.key.number == n).filter(|s| {
                            s.state == CrState::Merged.as_str()
                                || s.state == CrState::Closed.as_str()
                        });
                        match done {
                            None if resting(n) => report.gone_skipped += 1,
                            None => wanted.push(n),
                            // Stored merged or closed (a webhook saw it before the link, or
                            // its projection failed): not read again, but a row still open
                            // gets the stored state.
                            Some(s) if f.pr.state == PrState::Open => {
                                if !cached.iter().any(|c| c.change.number == n)
                                    && let Ok(snap) = PrSnapshot::from_stored(s)
                                {
                                    cached.push(snap);
                                }
                            }
                            Some(_) => {}
                        }
                    }
                    for n in wanted {
                        let known = stored.iter().find(|s| s.key.number == n).map(known_of);
                        report.observed_one += 1;
                        // An owner's Recheck or a task change reads its linked PRs (one just
                        // merged or closed) on the whole share; any other item, in the
                        // background.
                        let class = match work.origin {
                            crate::store::WorkOrigin::Manual | crate::store::WorkOrigin::Rule => {
                                super::source::BudgetClass::Priority
                            }
                            _ => super::source::BudgetClass::Background,
                        };
                        let started = self.clock.now();
                        let read = self.forge.observe_one(&repo, n, known.as_ref());
                        match super::source::with_class(class, read).await {
                            Ok(Some(mut s)) => {
                                report.read += 1;
                                carry_landing(std::slice::from_mut(&mut s), &stored);
                                if let Some(list) = &stacks {
                                    apply_stacks(std::slice::from_mut(&mut s), list, stacks_at);
                                    keep_stack_since(std::slice::from_mut(&mut s), &stored);
                                }
                                carry_stack(std::slice::from_mut(&mut s), &stored);
                                self.extend(std::slice::from_mut(&mut s)).await;
                                if self.upsert(&s).await? {
                                    report.written += 1;
                                }
                                self.found_again(&repo, &gone, true).await?;
                                snaps.push(s);
                            }
                            Ok(None) => {
                                report.linked_missing += 1;
                                (self.log)(format!(
                                    "engine: observe {}/{}: linked PR #{n} not found, marked gone",
                                    repo.host, repo.path
                                ));
                                self.mark_gone(&repo, n, started).await?;
                            }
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
                    // Tasks whose followed PRs span repositories: their Merged stage's
                    // commit is in one of them only.
                    let mut repos_of: std::collections::HashMap<crate::domain::TaskId, String> =
                        std::collections::HashMap::new();
                    let mut multi: HashSet<crate::domain::TaskId> = HashSet::new();
                    for f in &linked {
                        let r = norm(&f.pr.repo);
                        match repos_of.get(&f.task.id) {
                            Some(seen) if *seen != r => {
                                multi.insert(f.task.id);
                            }
                            Some(_) => {}
                            None => {
                                repos_of.insert(f.task.id, r);
                            }
                        }
                    }
                    let linked: Vec<&InFlight> = linked
                        .iter()
                        .filter(|f| norm(&f.pr.repo) == repo_norm)
                        .collect();
                    // PRs observed in this item are already stored; only a changed delivery
                    // view is written again. The release side is extra: a failed read (a missing
                    // Contents or Deployments permission, a limit) is logged and recorded on the
                    // PR's delivery view per source, keeps what was read, and never fails the item.
                    // Where linked merged PRs whose stack walk misses the default branch went,
                    // before the delivery read, which compares against where they landed.
                    let landing_before: Vec<Option<LandingView>> =
                        snaps.iter().map(|s| s.landing.clone()).collect();
                    let landed = self
                        .refresh_landing(&repo, &linked, &mut snaps, &stored)
                        .await;
                    let changed = snaps
                        .iter()
                        .zip(&landing_before)
                        .filter(|(s, b)| s.landing != **b)
                        .map(|(s, _)| s);
                    for s in changed {
                        if self.upsert(s).await? {
                            report.written += 1;
                        }
                    }
                    for s in &landed {
                        if self.upsert(s).await? {
                            report.written += 1;
                        }
                    }
                    // The stored rows as they are now, for the delivery read.
                    let stored: Vec<StoredSnapshot> = stored
                        .iter()
                        .map(|row| {
                            match landed.iter().find(|s| s.change.number == row.key.number) {
                                Some(s) => StoredSnapshot {
                                    snapshot: s.to_json(),
                                    ..row.clone()
                                },
                                None => row.clone(),
                            }
                        })
                        .collect();
                    let before: Vec<Option<DeliveryView>> =
                        snaps.iter().map(|s| s.delivery.clone()).collect();
                    let mut refreshed = self
                        .refresh_delivery(&repo, &linked, &multi, &mut snaps, &stored)
                        .await;
                    self.extend(&mut refreshed).await;
                    let changed = snaps
                        .iter()
                        .zip(&before)
                        .filter(|(s, b)| s.delivery != **b)
                        .map(|(s, _)| s);
                    for s in changed {
                        if self.upsert(s).await? {
                            report.written += 1;
                        }
                    }
                    for s in &refreshed {
                        if self.upsert(s).await? {
                            report.written += 1;
                        }
                    }
                    Ok(())
                })))
                .catch_unwind()
                .await
                .unwrap_or_else(|p| {
                    Err(ItemError::Panic(crate::embed::supervisor::panic_message(
                        &*p,
                    )))
                });
                self.project_all(&repo, &snaps, &cached, &stored).await;
                return rest;
            }
        }
        self.extend(&mut snaps).await;
        // Merged and closed PRs first: a stacked child read in the same pass then sees its
        // parent's merge on the rows (`Projector::noticed_retarget`).
        snaps.sort_by_key(|s| s.change.state == CrState::Open);
        for s in &snaps {
            if self.store_and_project(s, &stored).await? {
                report.written += 1;
            }
        }
        self.found_again(&repo, &gone, !snaps.is_empty()).await
    }

    /// Reads whether each linked merged PR of `repo` whose stack walk does not reach the
    /// default branch (`needs_landing_check`) landed there anyway, into its `LandingView`:
    /// whether the default branch contains its merge commit (`Forge::contains`), and the PR
    /// that merged the branch it merged into into the default branch (`Forge::merged_from`,
    /// for a parent the engine never observed, or one squashed or rebased).
    ///
    /// At most `MAX_LANDING_CHECKS` PRs per item, the least recently checked first (never
    /// checked before any), each read again only once its last check is `LANDING_RECHECK` old, never once it shows the PR landed, and never for a PR merged
    /// more than `LANDING_MAX_AGE` ago. A failed read is logged and recorded on that PR's
    /// view as its error class (the rule then skips with "couldn't verify landing"); the
    /// other PRs carry on. A PR observed in this item (`snaps`) is updated in place; any
    /// other's stored snapshot is returned with its new view.
    async fn refresh_landing(
        &self,
        repo: &super::model::ForgeRepo,
        linked: &[&InFlight],
        snaps: &mut [PrSnapshot],
        stored: &[StoredSnapshot],
    ) -> Vec<PrSnapshot> {
        let mut out: Vec<PrSnapshot> = Vec::new();
        let mut seen: HashSet<i64> = HashSet::new();
        let now = self.clock.now();
        let candidates: Vec<PrSnapshot> = snaps
            .iter()
            .cloned()
            .chain(
                stored
                    .iter()
                    .filter(|s| !snaps.iter().any(|o| o.change.number == s.key.number))
                    .filter_map(|s| PrSnapshot::from_stored(s).ok()),
            )
            .collect();
        let recorded = |n: i64| {
            linked
                .iter()
                .find(|g| g.pr.number == Some(n))
                .and_then(|g| g.pr.stacked_on.map(|(_, p)| p))
        };
        let log_failure = |what: String, e: &ObserveError| {
            (self.log)(format!(
                "engine: {what} {}/{}: {}: {e}",
                repo.host,
                repo.path,
                e.class()
            ));
        };
        // Every PR due a check, then the least recently checked first (never checked before
        // any), so PRs that keep failing cannot hold the allowance from the rest.
        let mut due = Vec::new();
        for f in linked {
            if (!f.delivery.stages.contains(&DeliveryStage::Merged)
                && f.task.expected_prs.is_none())
                || f.task
                    .delivery_stage
                    .is_some_and(|stage| stage >= DeliveryStage::Merged)
            {
                continue;
            }
            let Some(n) = f.pr.number else { continue };
            if !seen.insert(n) {
                continue;
            }
            let in_item = snaps.iter().position(|s| s.change.number == n);
            let snap = match in_item {
                Some(i) => snaps[i].clone(),
                None => match stored
                    .iter()
                    .find(|s| s.key.number == n)
                    .and_then(|s| PrSnapshot::from_stored(s).ok())
                {
                    Some(s) => s,
                    None => continue,
                },
            };
            if !needs_landing_check(&snap, &parent_chain(&snap, &candidates, &recorded)) {
                continue;
            }
            let (Some(commit), Some(default)) = (
                snap.change.merge_commit_sha.clone(),
                snap.change.default_branch.clone(),
            ) else {
                continue;
            };
            if snap
                .change
                .merged_at
                .is_none_or(|m| now - m > LANDING_MAX_AGE)
            {
                continue;
            }
            let last = snap.current_landing().map(|v| v.read_at);
            if last.is_some_and(|at| now - at < LANDING_RECHECK) {
                continue;
            }
            due.push((last, n, in_item, snap, commit, default));
        }
        due.sort_by_key(|(last, ..)| *last);
        for (_, n, in_item, mut snap, commit, default) in due.into_iter().take(MAX_LANDING_CHECKS) {
            let mut view = LandingView {
                read_at: now,
                commit: commit.clone(),
                default_branch: default.clone(),
                contained: None,
                via: None,
                error: None,
            };
            // The PR's own merge commit against the default branch (GitHub: compare
            // `{commit}...{default}`, `ahead` or `identical` when the branch holds it), never
            // the branch it merged into.
            match self.forge.contains(repo, &commit, &default).await {
                Ok(c) => view.contained = c,
                Err(e) => {
                    log_failure(format!("landing of #{n} on {default}"), &e);
                    view.error = Some(e.class().to_string());
                }
            }
            if view.error.is_none() {
                let target = snap.change.target_branch.clone();
                match self.forge.merged_from(repo, &target, &default).await {
                    Ok(all) => {
                        view.via = all.and_then(|all| pick_via(all, snap.change.merged_at));
                    }
                    Err(e) => {
                        log_failure(format!("PRs merged from {target} for #{n}"), &e);
                        // Contained already settles it; otherwise a squashed parent may
                        // be what this read missed.
                        if view.contained != Some(true) {
                            view.error = Some(e.class().to_string());
                        }
                    }
                }
            }
            snap.landing = Some(view);
            match in_item {
                Some(i) => snaps[i] = snap,
                None => out.push(snap),
            }
        }
        out
    }

    /// Reads where each linked merged PR of `repo` went, for projects with a GitHub
    /// Released or Deployed stage: one release (or tag) list and one deployment list per
    /// item, then compares, at most `MAX_COMPARES` per item, oldest candidate first, until
    /// one contains the merge commit. A compare stored on the PR's last snapshot for the same
    /// release or deployment is reused. A PR observed in this item (`snaps`) is updated in
    /// place; any other's stored snapshot is returned with its new `delivery`.
    ///
    /// Each source (releases, deployments) fails on its own: a failed list read or compare is
    /// logged and its error class recorded on the PR's view (`releases_error`,
    /// `deployments_error`), with whatever that source read before the failure; the other
    /// source and the other PRs carry on. A failed list read is not repeated for later PRs.
    /// A task in `multi` (its PRs span repositories) is judged per PR, not by the commit its
    /// Merged stage recorded.
    async fn refresh_delivery(
        &self,
        repo: &super::model::ForgeRepo,
        linked: &[&InFlight],
        multi: &HashSet<crate::domain::TaskId>,
        snaps: &mut [PrSnapshot],
        stored: &[StoredSnapshot],
    ) -> Vec<PrSnapshot> {
        type Listed<T> = Result<Option<Vec<T>>, &'static str>;
        let mut out: Vec<PrSnapshot> = Vec::new();
        let mut lists: std::collections::HashMap<&'static str, Listed<super::model::ReleaseSeen>> =
            std::collections::HashMap::new();
        let mut deploys: std::collections::HashMap<String, Listed<super::model::DeploymentSeen>> =
            std::collections::HashMap::new();
        let mut compares = 0usize;
        let mut seen: HashSet<i64> = HashSet::new();
        let now = self.clock.now();
        // Every PR of the repository known now (observed in this item, else stored): where
        // a follower's parent chain is read from.
        let candidates: Vec<PrSnapshot> = snaps
            .iter()
            .cloned()
            .chain(
                stored
                    .iter()
                    .filter(|s| !snaps.iter().any(|o| o.change.number == s.key.number))
                    .filter_map(|s| PrSnapshot::from_stored(s).ok()),
            )
            .collect();
        let log_failure = |what: &str, e: &ObserveError| {
            (self.log)(format!(
                "engine: {what} {}/{}: {}: {e}",
                repo.host,
                repo.path,
                e.class()
            ));
        };
        for f in linked {
            let Some(n) = f.pr.number else { continue };
            if !seen.insert(n) {
                continue;
            }
            let d = &f.delivery;
            let deploy_pending = d.stages.contains(&DeliveryStage::Deployed)
                && f.task
                    .delivery_stage
                    .is_none_or(|stage| stage < DeliveryStage::Deployed)
                && (!d.stages.contains(&DeliveryStage::Released)
                    || f.task
                        .delivery_stage
                        .is_some_and(|stage| stage >= DeliveryStage::Released));
            // While waiting for Deployed, keep comparing later releases too: the action
            // records each containing release on the task, so a deployment naming a later
            // version can still match it.
            let record_later_releases = deploy_pending
                && d.stages.contains(&DeliveryStage::Released)
                && f.task
                    .delivery_stage
                    .is_some_and(|stage| stage >= DeliveryStage::Released);
            let release_pending = d.stages.contains(&DeliveryStage::Released)
                && (f
                    .task
                    .delivery_stage
                    .is_none_or(|stage| stage < DeliveryStage::Released)
                    || record_later_releases);
            let releases_from = match d.release_source {
                ReleaseSource::GithubReleases if release_pending => Some(ReleaseList::Releases),
                ReleaseSource::GithubTags if release_pending => Some(ReleaseList::Tags),
                _ => None,
            };
            let deploys_on = d.deploy_source == DeploySource::GithubDeployments && deploy_pending;
            if releases_from.is_none() && !deploys_on {
                continue;
            }
            // The PR as observed now, else as stored.
            let in_item = snaps.iter().position(|s| s.change.number == n);
            let mut snap = match in_item {
                Some(i) => snaps[i].clone(),
                None => match stored
                    .iter()
                    .find(|s| s.key.number == n)
                    .and_then(|s| PrSnapshot::from_stored(s).ok())
                {
                    Some(s) => s,
                    None => continue,
                },
            };
            if snap.change.state != CrState::Merged {
                continue;
            }
            // The commit containment is judged by: the task's Merged stage's recorded commit
            // (the stack's last landing on the default branch, as the legacy `waiting_for`
            // pinned it), so a release made between two of a task's merges does not count;
            // else where this PR's work landed (a follower merged into its parent's branch,
            // and a squash or rebase merge of the parent rewrote it, so its own merge commit
            // is in no release).
            // The parent a linked PR's row records ranks first (`parent_rank`).
            let recorded = |n: i64| {
                linked
                    .iter()
                    .find(|g| g.pr.number == Some(n))
                    .and_then(|g| g.pr.stacked_on.map(|(_, p)| p))
            };
            let landed = landing_commit(&snap, &parent_chain(&snap, &candidates, &recorded));
            // A task with PRs in several repositories recorded one repository's commit at
            // Merged: each PR is judged by where its own work landed.
            let stage_sha = f
                .merged_sha
                .as_deref()
                .filter(|_| !multi.contains(&f.task.id));
            let Some((merge_sha, merged_at)) =
                containment_commit(stage_sha, landed, snap.change.merged_at)
            else {
                continue;
            };
            let previous = stored
                .iter()
                .find(|s| s.key.number == n)
                .and_then(|s| PrSnapshot::from_stored(s).ok())
                .and_then(|p| {
                    let compared = p
                        .delivery
                        .as_ref()
                        .and_then(|d| d.commit.clone())
                        .or(p.change.merge_commit_sha.clone());
                    // A compare answered for another commit says nothing about this one.
                    p.delivery
                        .filter(|_| compared.is_some_and(|c| c.eq_ignore_ascii_case(&merge_sha)))
                });
            let known = |id: &str| -> Option<bool> {
                let p = previous.as_ref()?;
                p.releases
                    .iter()
                    .flatten()
                    .map(|r| (&r.id, r.contains))
                    .chain(p.deployments.iter().flatten().map(|d| (&d.id, d.contains)))
                    .find(|(i, _)| i.as_str() == id)
                    .and_then(|(_, c)| c)
            };
            let mut view = DeliveryView {
                read_at: now,
                releases: None,
                deployments: None,
                releases_error: None,
                deployments_error: None,
                commit: Some(merge_sha.clone()),
            };
            if let Some(list) = releases_from {
                let word = match list {
                    ReleaseList::Releases => "releases",
                    ReleaseList::Tags => "tags",
                };
                if !lists.contains_key(word) {
                    let got = self.forge.releases(repo, list).await.map_err(|e| {
                        log_failure(word, &e);
                        e.class()
                    });
                    lists.insert(word, got);
                }
                match lists[word].clone() {
                    Err(class) => view.releases_error = Some(class.to_string()),
                    Ok(None) => {}
                    Ok(Some(all)) => {
                        let mut rows = all;
                        let mut found = false;
                        for r in rows.iter_mut() {
                            let eligible = !r.draft
                                && !r.prerelease
                                && crate::delivery::signal::tag_matches(
                                    d.tag_pattern.as_deref(),
                                    &r.tag,
                                )
                                && match (r.published_at, merged_at) {
                                    (Some(p), Some(m)) => p >= m,
                                    _ => true,
                                };
                            if !eligible
                                || (found && !record_later_releases)
                                || view.releases_error.is_some()
                            {
                                continue;
                            }
                            r.contains = known(&r.id);
                            if r.contains.is_none() && compares < MAX_COMPARES {
                                compares += 1;
                                match self.forge.contains(repo, &merge_sha, &r.tag).await {
                                    Ok(c) => r.contains = c,
                                    Err(e) => {
                                        log_failure(&format!("compare #{n} with {}", r.tag), &e);
                                        view.releases_error = Some(e.class().to_string());
                                    }
                                }
                            }
                            found = r.contains == Some(true);
                        }
                        view.releases = Some(rows);
                    }
                }
            }
            if deploys_on {
                let env = d.required_environment.trim().to_string();
                // Every environment is read: a deployment of the exact merge commit to
                // another one is noted on the task.
                if !deploys.contains_key("") {
                    let got = self.forge.deployments(repo, None).await.map_err(|e| {
                        log_failure("deployments", &e);
                        e.class()
                    });
                    deploys.insert(String::new(), got);
                }
                match deploys[""].clone() {
                    Err(class) => view.deployments_error = Some(class.to_string()),
                    Ok(None) => {}
                    Ok(Some(all)) => {
                        let mut rows = all;
                        let mut found = false;
                        for dep in rows.iter_mut() {
                            if !env.is_empty() && !dep.environment.eq_ignore_ascii_case(&env) {
                                dep.contains = (dep.state == DeployState::Success)
                                    .then(|| dep.sha.eq_ignore_ascii_case(&merge_sha));
                                continue;
                            }
                            let after = merged_at.is_none_or(|m| dep.created_at >= m);
                            if dep.state != DeployState::Success
                                || !after
                                || found
                                || view.deployments_error.is_some()
                            {
                                continue;
                            }
                            dep.contains = known(&dep.id);
                            if dep.contains.is_none() && compares < MAX_COMPARES {
                                compares += 1;
                                match self.forge.contains(repo, &merge_sha, &dep.sha).await {
                                    Ok(c) => dep.contains = c,
                                    Err(e) => {
                                        log_failure(&format!("compare #{n} with {}", dep.id), &e);
                                        view.deployments_error = Some(e.class().to_string());
                                    }
                                }
                            }
                            found = dep.contains == Some(true);
                        }
                        view.deployments = Some(rows);
                    }
                }
            }
            snap.delivery = Some(view);
            match in_item {
                Some(i) => snaps[i] = snap,
                None => out.push(snap),
            }
        }
        out
    }

    /// Runs `work`, then finishes its lease (`Done`, or `Retry` with the backoff) and logs
    /// the observe in `engine_observations` in the same store transaction: a finish and its
    /// log row commit together or not at all, keyed by this claim's lease token. A lease
    /// another worker took over finishes nothing and logs nothing (that worker logs the
    /// item); a finish that fails in the store logs nothing either, and the lease runs out
    /// and the item is claimed, run and logged again.
    async fn run_and_finish(&self, work: EngineWork, reconcile: time::Duration) -> bool {
        let started_at = self.clock.now();
        let timer = std::time::Instant::now();
        let mut report = ItemReport::default();
        // The item's reads use its origin's budget class and are recorded as its source.
        let (result, source) = super::source::run(work.origin, work.origin_detail.clone(), async {
            // Boxed: the leader loop's stack is tight.
            match AssertUnwindSafe(Box::pin(self.run_into(&work, &mut report)))
                .catch_unwind()
                .await
            {
                Ok(r) => r,
                Err(p) => Err(ItemError::Panic(crate::embed::supervisor::panic_message(
                    &*p,
                ))),
            }
        })
        .await;
        let duration_ms = i64::try_from(timer.elapsed().as_millis()).unwrap_or(i64::MAX);
        let now = self.clock.now();
        let Some(token) = work.lease_token else {
            (self.log)(format!(
                "engine: observe {}/{}: claimed item has no lease token",
                work.key.host, work.key.repo_path
            ));
            return false;
        };
        let ok = result.is_ok();
        if let (Some(p), Some((repo, _))) = (&self.projector, work_target(&work)) {
            let err = match &result {
                Ok(_) => None,
                Err(ItemError::Observe(e)) => Some(e),
                Err(_) => Some(&ObserveError::Decode),
            };
            if let Err(e) = p.report_health(&repo, err).await {
                (self.log)(format!("engine: record source health: {e}"));
            }
        }
        let failure = result.as_ref().err().map(|e| {
            let not_before = match e {
                ItemError::Observe(o) => retry_at(o, work.attempts, now, reconcile),
                ItemError::UnknownForge(_) => {
                    retry_at(&ObserveError::NotFound, work.attempts, now, reconcile)
                }
                ItemError::Store(_) | ItemError::Panic(_) => retry_at(
                    &ObserveError::Transient(String::new()),
                    work.attempts,
                    now,
                    reconcile,
                ),
            };
            (e.class(), e.to_string(), not_before)
        });
        if let Some((class, message, _)) = &failure {
            (self.log)(format!(
                "engine: observe {}/{}: {class}: {message}",
                work.key.host, work.key.repo_path
            ));
        }
        let end = match &failure {
            None => WorkEnd::Done,
            Some((class, message, not_before)) => WorkEnd::Retry {
                not_before: *not_before,
                error_class: class,
                error: message,
            },
        };
        let log = NewEngineObservation {
            id: token,
            key: &work.key,
            reason: work.reason,
            attempt: work.attempts,
            started_at,
            finished_at: now,
            duration_ms,
            outcome: if ok {
                ObserveOutcome::Ok
            } else {
                ObserveOutcome::Failed
            },
            error_class: failure.as_ref().map(|(c, _, _)| *c),
            error: failure.as_ref().map(|(_, m, _)| m.as_str()),
            prs_read: i64::try_from(report.read).unwrap_or(i64::MAX),
            written: i64::try_from(report.written).unwrap_or(i64::MAX),
            truncated: report.truncated,
            source: &source,
        };
        // Counted as finished only once the store took the finish (and its log row): a lost
        // lease or a failed write did not finish the item, so it is not reported as done.
        let finished = match self
            .store
            .finish_engine_work_logged(work.id, token, end, now, &log)
            .await
        {
            Ok(true) => true,
            Ok(false) => {
                (self.log)(format!(
                    "engine: observe {}/{}: lease lost before finish; not logged",
                    work.key.host, work.key.repo_path
                ));
                false
            }
            Err(e) => {
                (self.log)(format!(
                    "engine: observe {}/{}: store: {e}",
                    work.key.host, work.key.repo_path
                ));
                false
            }
        };
        ok && finished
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

/// The commit a merged PR's releases and deployments are compared with, and since when a
/// release counts: the task's Merged stage's recorded commit when it is a plain SHA (the
/// stack's last landing on the default branch, as the legacy `waiting_for` pinned it, so a
/// release made between two of a task's merges does not count), else where this PR's work
/// landed (`landed`). `None` with neither.
pub(crate) fn containment_commit(
    stage_sha: Option<&str>,
    landed: Result<Landed, String>,
    merged_at: Option<OffsetDateTime>,
) -> Option<(String, Option<OffsetDateTime>)> {
    let stage = stage_sha.filter(|m| !m.is_empty() && m.bytes().all(|b| b.is_ascii_hexdigit()));
    match (stage, landed) {
        (Some(sha), Ok(l)) => Some((sha.to_string(), l.at.or(merged_at))),
        (Some(sha), Err(_)) => Some((sha.to_string(), merged_at)),
        (
            None,
            Ok(Landed {
                sha: Some(sha), at, ..
            }),
        ) => Some((sha, at.or(merged_at))),
        (None, _) => None,
    }
}

#[cfg(test)]
mod containment_tests {
    use time::macros::datetime;

    use super::*;

    #[test]
    fn the_task_level_commit_wins_over_a_prs_own_landing() {
        // A task's first PR landed as aaaa1111 at 10:00; its Merged stage recorded the
        // stack's last landing, bbbb2222. A release between the two merges contains only
        // aaaa1111, so containment is judged by bbbb2222.
        let at = Some(datetime!(2026-12-09 10:00 UTC));
        let own = || {
            Ok(Landed {
                by: 7,
                sha: Some("aaaa1111".into()),
                at,
            })
        };
        assert_eq!(
            containment_commit(Some("bbbb2222"), own(), at),
            Some(("bbbb2222".to_string(), at))
        );
        // No stage commit (or not a plain SHA): the PR's own landing.
        assert_eq!(
            containment_commit(None, own(), at),
            Some(("aaaa1111".to_string(), at))
        );
        assert_eq!(
            containment_commit(Some("not a sha"), own(), at),
            Some(("aaaa1111".to_string(), at))
        );
        // Waiting on an open parent with no stage commit: nothing to compare yet.
        assert_eq!(containment_commit(None, Err("follows".into()), at), None);
    }
}

#[cfg(test)]
mod known_tests {
    use serde_json::json;
    use time::macros::datetime;

    use super::*;
    use crate::delivery::engine::model::ChangedFile;
    use crate::store::{PrKey, StoredSnapshot};

    fn stored(head: &str, change: serde_json::Value) -> StoredSnapshot {
        StoredSnapshot {
            key: PrKey {
                forge: "github".into(),
                host: "github.com".into(),
                repo_path: "acme/web".into(),
                number: 7,
            },
            head_sha: head.into(),
            base_sha: "bbb".into(),
            state: "open".into(),
            draft: false,
            ci: "passing".into(),
            merge_state: "clean".into(),
            patch_hash: Some("h".into()),
            snapshot: json!({ "change": change }),
            credential: "token".into(),
            taken_at: datetime!(2026-12-09 10:00 UTC),
            revision: 0,
        }
    }

    #[test]
    fn a_listed_file_list_is_read_back_for_its_own_head_only() {
        let files = json!([{"path": "new.rs", "additions": 0, "deletions": 0,
            "change": "renamed", "previous_path": "old.rs"}]);
        let listed = stored(
            "aaa",
            json!({"head_sha": "aaa", "target_branch": "main", "files": files,
                "files_complete": false, "files_listed": true}),
        );
        let k = known_of(&listed);
        let got = k.files.expect("the listed files are carried");
        assert!(!got.complete);
        assert!(got.hunks.is_none(), "legacy snapshots predate hunk storage");
        assert_eq!(
            got.files,
            vec![ChangedFile {
                path: "new.rs".into(),
                additions: 0,
                deletions: 0,
                change: "renamed".into(),
                previous_path: Some("old.rs".into()),
            }]
        );
        // The query's first page is not a listed file list.
        let page = stored(
            "aaa",
            json!({"head_sha": "aaa", "files": files, "files_complete": true}),
        );
        assert_eq!(known_of(&page).files, None);
        // A snapshot whose files name another head than the row's carries none.
        let other = stored(
            "aaa",
            json!({"head_sha": "bbb", "files": files, "files_complete": true,
                "files_listed": true}),
        );
        assert_eq!(known_of(&other).files, None);
    }
}
