//! Phase 3, releases and tags: for each repo with merged tasks waiting for Released, its
//! release (or tag) list, then for each new eligible release, oldest first, which waiting
//! tasks its commit contains (`contain::contained`), handed to
//! `DeliveryService::apply_release` with `source: github`.
//!
//! A release is new while its delivery id (`github:release:<id>`, `github:tag:<name>`) is
//! not in the project's signal log, and eligible when it is neither a draft nor a
//! prerelease, its tag matches the project's tag prefix, and it was published after the
//! oldest waiting task merged (so a first poll does not replay the repo's history). When the
//! cycle's cap cuts its compares short, the tasks it did check are applied without the
//! delivery id, so the release stays new and the rest are checked against it next cycle; the
//! attempt that leaves nothing unchecked carries the id. A published release already applied
//! is reconciled with eligible merges whose containment is still unknown, and with any tasks
//! in the version that still need to advance. Reconciliation applies without a delivery id.
//!
//! Tasks at Released that still wait for Deployed are checked against every new release too,
//! each with its own compare, and recorded in its version when it contains them (they do not
//! move): a deploy report that names only a newer version (`axl report deployed`, a webhook)
//! then moves them, whatever released them first (an older GitHub release, a generic report)
//! and whatever was released in between (a hotfix line). A list's
//! ETag is committed only once every eligible entry was handled, for the projects and waiting
//! tasks it was handled for; until then, or when a task starts waiting, it is read in full.

use std::collections::{BTreeMap, HashMap, HashSet};

use time::OffsetDateTime;

use super::{PollState, Poller, RepoWork, Run, fresh_key, hex};
use crate::delivery::github::api::{Commit, Compare, Release, Tag};
use crate::delivery::github::budget::{PRIORITY_REST, WorkItem, WorkKind};
use crate::delivery::github::client::Fetched;
use crate::delivery::github::contain::{CompareRead, Comparer, Waiting, contained};
use crate::delivery::links::RepoRef;
use crate::delivery::signal::{ReleaseSignal, TaskRef, check_url, check_version};
use crate::domain::{
    DeliveryStage, ProjectDelivery, ProjectId, ReleaseSource, SignalSource, TaskId,
};
use crate::store::InFlight;

/// The release list read (GitHub's newest first).
pub(super) const RELEASES_PATH: &str = "/releases?per_page=20";
/// The tag list read.
pub(super) const TAGS_PATH: &str = "/tags?per_page=50";
/// A tag carries no date, so its commit's date stands in; a tag committed this long before
/// the oldest waiting merge still counts (committer dates are set by whoever committed).
const TAG_SLACK: time::Duration = time::Duration::days(1);

type MergeKey = (TaskId, String, OffsetDateTime);

fn merge_key(waiting: &Waiting) -> MergeKey {
    (waiting.task, waiting.merge_sha.clone(), waiting.merged_at)
}

/// What phase 3 remembers between cycles (in memory; a restart only costs requests).
#[derive(Default)]
pub(in crate::delivery::github) struct StageState {
    /// Lists (`fresh_key`) this process has applied, with the projects (and their settings)
    /// they were applied for: until then, or once those change, they are read in full (the
    /// stored ETag answers `304` for what an earlier set of projects already handled).
    pub(super) lists_applied: HashMap<String, String>,
    /// Per release (`"<repo> <id>"`): the commit its tag names.
    pub(super) release_shas: HashMap<String, String>,
    /// Per commit (`"<repo> <sha>"`): its committer date (tags).
    pub(super) commit_dates: HashMap<String, OffsetDateTime>,
    /// Per project and deployment: the tasks found not contained while it is retried.
    pub(super) checked: HashMap<String, HashSet<TaskId>>,
    /// Per project and release or tag: the merges found not contained. A corrected merge
    /// SHA or date gets a new check. An entry goes once its release drops off the list.
    excluded_merges: HashMap<String, HashSet<MergeKey>>,
    /// Per project and delivery id: the range compare against the previous release was
    /// answered, so a retry goes straight to the compares per task.
    pub(super) range_read: HashSet<String>,
    /// Per project, for the release list being applied: its tasks at Released that still
    /// wait for Deployed (a release records those it contains; see the module comment).
    /// Tasks a release in the same list moves join it at once.
    pub(super) released: HashMap<ProjectId, Vec<Waiting>>,
    /// Per project: releases started but not finished (their compares deferred), kept in
    /// hand so one that drops off the 20-entry list while it waits is still finished.
    pub(super) unfinished: HashMap<ProjectId, HashMap<i64, Release>>,
    /// Commit reads (`"<repo> <release id>"` for a release's tag, `"<repo> <sha>"` for a
    /// tag's date) GitHub answered without a usable commit: passed over from then on, so
    /// one cannot take the only read a low cap leaves every cycle.
    pub(super) missing: HashSet<String>,
    /// Per deployment (`"<repo> <id>"`): its settled latest status and URL (`success`, or a
    /// failure that never counts).
    pub(super) deploy_states: HashMap<String, (String, Option<String>)>,
    /// Per repo: the deployment whose status was last read and found still pending. The
    /// next cycle starts after it, so a deployment pending forever cannot take the one
    /// status read a low cap leaves every cycle.
    pub(super) deploy_cursor: HashMap<String, i64>,
}

/// Whether `name` is safe in a request path (`/commits/{name}`): no empty, `.` or `..`
/// segment, which would resolve to another endpoint.
fn plain_ref(name: &str) -> bool {
    name.split('/')
        .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// Whether `tag` matches the project's tag prefix: anything without one; `prefix*` by its
/// prefix; a pattern without `*` only itself.
pub fn tag_matches(pattern: Option<&str>, tag: &str) -> bool {
    match pattern.map(str::trim).filter(|p| !p.is_empty()) {
        None => true,
        Some(p) => match p.strip_suffix('*') {
            Some(prefix) => tag.starts_with(prefix),
            None => tag == p,
        },
    }
}

/// The tasks of `d`'s project waiting for `stage`: merged (with a merge commit), not at
/// `stage` yet, and only when the project's stages reach `stage`. `in_flight` already holds
/// only open tasks before their project's last stage. A task with several PRs waits once,
/// with the merge commit its Merged stage recorded (its last merge into the default branch,
/// not a later merge into another branch); without one, its PR merged last.
pub fn waiting_for(
    in_flight: &[InFlight],
    d: &ProjectDelivery,
    stage: DeliveryStage,
) -> Vec<Waiting> {
    if d.last_stage().is_none_or(|last| last < stage) {
        return Vec::new();
    }
    // The merge commit each task's Merged stage recorded, when one of its PRs has it.
    let rows = waiting_rows(in_flight, d, stage);
    let recorded: HashSet<(TaskId, &str)> = in_flight
        .iter()
        .filter_map(|f| Some((f.task.id, f.merged_sha.as_deref()?)))
        .filter(|(t, m)| {
            rows.iter()
                .any(|w| w.task == *t && w.merge_sha.eq_ignore_ascii_case(m))
        })
        .collect();
    let mut out: Vec<Waiting> = Vec::new();
    for w in rows {
        let follows = |w: &Waiting| {
            recorded
                .iter()
                .any(|(t, m)| *t == w.task && w.merge_sha.eq_ignore_ascii_case(m))
        };
        let pinned = recorded.iter().any(|(t, _)| *t == w.task);
        match out.iter_mut().find(|x| x.task == w.task) {
            _ if pinned && !follows(&w) => {}
            Some(x) if pinned || w.merged_at > x.merged_at => *x = w,
            Some(_) => {}
            None => out.push(w),
        }
    }
    out
}

/// `waiting_for`, one entry per merged PR, plus the merge commit a task's Merged stage
/// recorded when none of its own PRs carries it: a stacked PR that followed another task's
/// PR into the default branch landed with that PR's (squash or rebase) commit.
fn waiting_rows(in_flight: &[InFlight], d: &ProjectDelivery, stage: DeliveryStage) -> Vec<Waiting> {
    let waiting: Vec<&InFlight> = in_flight
        .iter()
        .filter(|f| f.task.project_id == d.project_id)
        .filter(|f| {
            f.task
                .delivery_stage
                .is_some_and(|s| s >= DeliveryStage::Merged && s < stage)
        })
        .collect();
    let mut rows: Vec<Waiting> = waiting
        .iter()
        .filter_map(|f| {
            let sha = f.pr.merge_commit_sha.as_deref().filter(|s| hex(s))?;
            Some(Waiting {
                task: f.task.id,
                merge_sha: sha.to_ascii_lowercase(),
                merged_at: f.pr.merged_at.unwrap_or(f.waiting_since),
                recorded_at: f.waiting_since,
            })
        })
        .collect();
    for f in &waiting {
        let Some(sha) = f.merged_sha.as_deref().filter(|s| hex(s)) else {
            continue;
        };
        if rows
            .iter()
            .any(|w| w.task == f.task.id && w.merge_sha.eq_ignore_ascii_case(sha))
        {
            continue;
        }
        rows.push(Waiting {
            task: f.task.id,
            merge_sha: sha.to_ascii_lowercase(),
            merged_at: f.waiting_since,
            recorded_at: f.waiting_since,
        });
    }
    rows
}

/// Whether `d` reads releases (`Releases`), tags (`Tags`) or deployments (`Deployments`).
fn reads(d: &ProjectDelivery, kind: &WorkKind) -> bool {
    match kind {
        WorkKind::Releases => d.release_source == ReleaseSource::GithubReleases,
        WorkKind::Tags => d.release_source == ReleaseSource::GithubTags,
        WorkKind::Deployments => d.deploy_source == crate::domain::DeploySource::GithubDeployments,
        _ => false,
    }
}

fn stage_of(kind: &WorkKind) -> DeliveryStage {
    match kind {
        WorkKind::Deployments => DeliveryStage::Deployed,
        _ => DeliveryStage::Released,
    }
}

/// The projects of `w` that read `kind`, each with its tasks waiting for that stage (only
/// those with some).
pub(super) fn waiting_projects<'a>(
    w: &'a RepoWork,
    in_flight: &[InFlight],
    kind: &WorkKind,
) -> Vec<(&'a ProjectDelivery, Vec<Waiting>)> {
    w.deliveries
        .iter()
        .filter(|d| reads(d, kind))
        .map(|d| (d, waiting_for(in_flight, d, stage_of(kind))))
        .filter(|(d, waiting)| !waiting.is_empty() || carries(in_flight, d, kind))
        .collect()
}

/// Whether `d`'s releases are worth reading with no task waiting for Released: tasks at
/// Released still wait for Deployed, and a new release that contains them must record them
/// in its version (`release_one`), so a deploy naming it moves them.
fn carries(in_flight: &[InFlight], d: &ProjectDelivery, kind: &WorkKind) -> bool {
    matches!(kind, WorkKind::Releases | WorkKind::Tags)
        && !released_waiting(in_flight, d).is_empty()
}

/// The projects a phase 3 list is read for, with the settings that decide what they take
/// from it and the tasks still waiting. A list applied for one set says nothing for
/// another: a project that starts reading it (a new source, a new prefix) or a task that
/// starts waiting (a merge recorded late, a merged PR linked late) must see it in full, so
/// releases already applied are checked for it too.
pub(super) fn projects_sig(projects: &[(&ProjectDelivery, Vec<Waiting>)]) -> String {
    let mut parts: Vec<String> = projects
        .iter()
        .map(|(d, waiting)| {
            let mut tasks: Vec<String> = waiting.iter().map(|x| x.task.to_string()).collect();
            tasks.sort();
            format!(
                "{}:{}:{}:{}:{}:{}",
                d.project_id,
                d.release_source.as_str(),
                d.tag_pattern.as_deref().unwrap_or_default(),
                d.deploy_source.as_str(),
                d.required_environment.to_ascii_lowercase(),
                tasks.join(",")
            )
        })
        .collect();
    parts.sort();
    parts.join(" ")
}

/// Includes the merge SHA and date of each waiting task. A corrected merge or a task that
/// reaches Released outside this list must see the full list of published releases.
fn release_sig(
    projects: &[(&ProjectDelivery, Vec<Waiting>)],
    released: &HashMap<ProjectId, Vec<Waiting>>,
) -> String {
    let mut merges: Vec<_> = projects
        .iter()
        .flat_map(|(d, waiting)| {
            waiting.iter().map(|x| (x, false)).chain(
                released
                    .get(&d.project_id)
                    .into_iter()
                    .flatten()
                    .map(|x| (x, true)),
            )
        })
        .map(|(x, released)| format!("{}:{}:{}:{released}", x.task, x.merge_sha, x.merged_at))
        .collect();
    merges.sort();
    format!("{} {}", projects_sig(projects), merges.join(","))
}

/// Phase 3's work: per repo, one release, tag and deployment read for the projects with
/// tasks waiting for it, waiting since the oldest such task's last stage.
pub(super) fn stage_work(
    in_flight: &[InFlight],
    repos: &BTreeMap<String, RepoWork>,
    skip: &HashSet<String>,
    first: &dyn Fn(&str, OffsetDateTime) -> OffsetDateTime,
) -> Vec<WorkItem> {
    let mut items = Vec::new();
    for (key, w) in repos {
        if skip.contains(key) {
            continue;
        }
        for kind in [WorkKind::Releases, WorkKind::Tags, WorkKind::Deployments] {
            let waiting: HashSet<TaskId> = waiting_projects(w, in_flight, &kind)
                .into_iter()
                .flat_map(|(d, ws)| {
                    let carried = if carries(in_flight, d, &kind) {
                        released_waiting(in_flight, d)
                    } else {
                        Vec::new()
                    };
                    ws.into_iter().chain(carried).map(|x| x.task)
                })
                .collect();
            let since = in_flight
                .iter()
                .filter(|f| waiting.contains(&f.task.id))
                .map(|f| f.waiting_since)
                .min();
            if let Some(since) = since {
                items.push(WorkItem {
                    repo: w.repo.clone(),
                    task: None,
                    pr: None,
                    kind,
                    waiting_since: first(key, since),
                    serviced: None,
                    priority: PRIORITY_REST,
                });
            }
        }
    }
    items
}

/// The containment check's comparer: compares through the poller's gate, under the cycle's
/// cap, never conditionally (a compare's result is used once).
pub(super) struct Gate<'a> {
    pub poller: &'a Poller,
    pub st: &'a mut PollState,
    pub run: &'a mut Run,
    pub repo: &'a RepoRef,
    pub projects: &'a [ProjectId],
}

impl Comparer for Gate<'_> {
    async fn compare(&mut self, base: &str, head: &str) -> CompareRead {
        if self.run.stopped || self.run.skip.contains(&self.repo.to_string()) {
            return CompareRead::NoRoom;
        }
        if self.run.left() == 0 {
            self.run.report.deferred += 1;
            return CompareRead::NoRoom;
        }
        let path = format!("/compare/{base}...{head}");
        self.st.fresh_next.insert(fresh_key(self.repo, &path));
        match self
            .poller
            .send::<Compare>(self.st, self.run, self.repo, self.projects, &path, true)
            .await
        {
            Some(Some(Fetched::Fresh { body, .. })) => CompareRead::Got(body),
            Some(None) => CompareRead::Missing,
            _ => CompareRead::Failed,
        }
    }
}

/// A release or tag to apply.
struct Candidate {
    delivery_id: String,
    version: String,
    sha: String,
    url: Option<String>,
    /// When it was published (releases); a task merged after it is not in it.
    at: Option<OffsetDateTime>,
}

/// Tasks to reconcile with an already settled release.
#[derive(Default)]
struct Reconciliation {
    compare: Vec<Waiting>,
    recorded: Vec<TaskId>,
}

impl Reconciliation {
    fn is_empty(&self) -> bool {
        self.compare.is_empty() && self.recorded.is_empty()
    }
}

fn recorded_waiting(
    waiting: &[Waiting],
    recorded: &[TaskId],
    at: Option<OffsetDateTime>,
) -> Vec<TaskId> {
    waiting
        .iter()
        .filter(|x| at.is_none_or(|t| x.merged_at <= t))
        .filter(|x| recorded.contains(&x.task))
        .map(|x| x.task)
        .collect()
}

fn exclude_merges(st: &mut PollState, key: String, waiting: &[Waiting], excluded: &[TaskId]) {
    st.stages.excluded_merges.entry(key).or_default().extend(
        waiting
            .iter()
            .filter(|x| excluded.contains(&x.task))
            .map(merge_key),
    );
}

/// What reading one entry's commit (or date) found.
enum Lookup<T> {
    Got(T),
    /// GitHub has no such commit: the entry is passed over.
    Missing,
    /// No room left, or the read failed: try again next cycle.
    Later,
}

impl Poller {
    /// Phase 3: the release, tag and deployment items the plan chose, in its order, each
    /// from the tasks waiting now (phase 1 may just have merged some).
    pub(super) async fn stage_phase(
        &self,
        st: &mut PollState,
        run: &mut Run,
        repos: &BTreeMap<String, RepoWork>,
        batch: &[WorkItem],
        now: OffsetDateTime,
    ) {
        let mut items: Vec<WorkItem> = batch
            .iter()
            .filter(|i| {
                matches!(
                    i.kind,
                    WorkKind::Releases | WorkKind::Tags | WorkKind::Deployments
                )
            })
            .cloned()
            .collect();
        if items.is_empty() {
            return;
        }
        items.sort_by_key(WorkItem::rank);
        let in_flight = self.in_flight().await;
        for item in items {
            if run.stopped {
                return;
            }
            let key = item.repo.to_string();
            let Some(w) = repos.get(&key) else { continue };
            if run.skip.contains(&key) {
                continue;
            }
            if run.left() < item.kind.cost() {
                run.report.deferred += 1;
                continue;
            }
            st.serviced.insert(super::work_key(&item), now);
            match item.kind {
                WorkKind::Deployments => self.deploy_work(st, run, w, &in_flight).await,
                ref kind => self.release_work(st, run, w, &in_flight, kind).await,
            }
        }
    }

    /// Reads `path` for phase 3: in full until this process applied it for the projects
    /// `sig` names (see `projects_sig`); a `404` skips only this read. `None` for nothing to
    /// do (a `304`, a failure, no room).
    pub(super) async fn stage_list<T: serde::de::DeserializeOwned>(
        &self,
        st: &mut PollState,
        run: &mut Run,
        w: &RepoWork,
        path: &str,
        sig: &str,
    ) -> Option<(T, Option<String>, String)> {
        let fresh = fresh_key(&w.repo, path);
        if st.stages.lists_applied.get(&fresh).map(String::as_str) != Some(sig) {
            st.fresh_next.insert(fresh.clone());
        }
        match self
            .send::<T>(st, run, &w.repo, &w.projects, path, true)
            .await
        {
            Some(Some(Fetched::Fresh {
                body, etag, key, ..
            })) => Some((body, etag, key)),
            _ => None,
        }
    }

    /// Commits a phase 3 list's ETag once everything on it was handled; otherwise the next
    /// read goes out in full.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn stage_list_done(
        &self,
        st: &mut PollState,
        repo: &RepoRef,
        path: &str,
        sig: &str,
        done: bool,
        key: &str,
        etag: Option<String>,
    ) {
        let fresh = fresh_key(repo, path);
        if done {
            st.stages.lists_applied.insert(fresh, sig.to_string());
            self.commit(key, etag).await;
        } else {
            st.stages.lists_applied.remove(&fresh);
            st.fresh_next.insert(fresh);
        }
    }

    async fn release_work(
        &self,
        st: &mut PollState,
        run: &mut Run,
        w: &RepoWork,
        in_flight: &[InFlight],
        kind: &WorkKind,
    ) {
        let mut projects = waiting_projects(w, in_flight, kind);
        // A project whose `release_stage` the engine owns is left to it.
        let mut owned = Vec::with_capacity(projects.len());
        for p in projects {
            match self
                .delivery
                .poller_acts(p.0.project_id, "release_stage")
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
        st.stages.released = projects
            .iter()
            .map(|(d, _)| (d.project_id, released_waiting(in_flight, d)))
            .collect();
        let tags = matches!(kind, WorkKind::Tags);
        let path = if tags { TAGS_PATH } else { RELEASES_PATH };
        let sig = release_sig(&projects, &st.stages.released);
        let mut done = true;
        let (key, etag) = if tags {
            let Some((list, etag, key)) = self.stage_list::<Vec<Tag>>(st, run, w, path, &sig).await
            else {
                return;
            };
            for (d, waiting) in projects.iter_mut() {
                done &= self.tags_for(st, run, w, d, waiting, &list).await;
                if run.stopped {
                    return;
                }
            }
            (key, etag)
        } else {
            let Some((list, etag, key)) = self
                .stage_list::<Vec<Release>>(st, run, w, path, &sig)
                .await
            else {
                return;
            };
            for (d, waiting) in projects.iter_mut() {
                done &= self.releases_for(st, run, w, d, waiting, &list).await;
                if run.stopped {
                    return;
                }
            }
            (key, etag)
        };
        // Applied for the tasks still waiting: one that starts waiting reads the list again.
        let applied = release_sig(&projects, &st.stages.released);
        self.stage_list_done(st, &w.repo, path, &applied, done, &key, etag)
            .await;
    }

    /// Applies `d`'s new eligible releases from `list`, oldest first; `false` while one is
    /// left to finish.
    async fn releases_for(
        &self,
        st: &mut PollState,
        run: &mut Run,
        w: &RepoWork,
        d: &ProjectDelivery,
        waiting: &mut Vec<Waiting>,
        list: &[Release],
    ) -> bool {
        // Releases after the oldest merge of a task waiting for Released, or of one at
        // Released that a new release may record (see `carries`).
        let Some(oldest) = waiting
            .iter()
            .chain(st.stages.released.get(&d.project_id).into_iter().flatten())
            .map(|x| x.merged_at)
            .min()
        else {
            return true;
        };
        // The list, plus releases started earlier that have since dropped off it.
        let mut all: Vec<Release> = list.to_vec();
        if let Some(kept) = st.stages.unfinished.get(&d.project_id) {
            for r in kept.values() {
                if !all.iter().any(|x| x.id == r.id) {
                    all.push(r.clone());
                }
            }
        }
        let mut eligible: Vec<(&Release, OffsetDateTime)> = all
            .iter()
            .filter(|r| !r.draft && !r.prerelease)
            .filter(|r| tag_matches(d.tag_pattern.as_deref(), &r.tag_name))
            .filter(|r| check_version(&r.tag_name).is_ok() && plain_ref(&r.tag_name))
            .filter_map(|r| r.published().filter(|at| *at >= oldest).map(|at| (r, at)))
            .collect();
        eligible.sort_by_key(|(r, at)| (*at, r.id));
        self.forget_checked(
            st,
            d,
            "github:release:",
            all.iter().map(|r| r.id.to_string()),
        );
        for (r, at) in eligible {
            let delivery_id = format!("github:release:{}", r.id);
            let late = match self.store.signal_seen(d.project_id, &delivery_id).await {
                Ok(false) => {
                    // Kept until it is finished (see `StageState::unfinished`).
                    st.stages
                        .unfinished
                        .entry(d.project_id)
                        .or_default()
                        .insert(r.id, r.clone());
                    None
                }
                Ok(true) => match self
                    .reconciliation(st, d, &delivery_id, &r.tag_name, waiting, Some(at))
                    .await
                {
                    Ok(late) if late.is_empty() => {
                        forget_unfinished(st, d, r.id);
                        continue;
                    }
                    Ok(late) => Some(late),
                    Err(()) => return false,
                },
                Err(e) => {
                    (self.log)(format!("cannot read the delivery log: {e}"));
                    return false;
                }
            };
            let sha_key = format!("{} {}", w.repo, r.id);
            if st.stages.missing.contains(&sha_key) {
                forget_unfinished(st, d, r.id);
                continue;
            }
            let sha = match st.stages.release_shas.get(&sha_key).cloned() {
                Some(sha) => sha,
                None => match self
                    .commit_of(st, run, w, &format!("/commits/{}", r.tag_name))
                    .await
                {
                    Lookup::Got(c) => {
                        let sha = c.sha.to_ascii_lowercase();
                        st.stages.release_shas.insert(sha_key, sha.clone());
                        sha
                    }
                    Lookup::Missing => {
                        st.stages.missing.insert(sha_key);
                        forget_unfinished(st, d, r.id);
                        continue;
                    }
                    Lookup::Later => return false,
                },
            };
            let c = Candidate {
                delivery_id,
                version: r.tag_name.clone(),
                sha,
                url: Some(r.html_url.clone()).filter(|u| check_url(u).is_ok()),
                at: Some(at),
            };
            let finished = match late {
                None => self.release_one(st, run, w, d, waiting, c).await,
                Some(late) => self.reconcile(st, run, w, d, waiting, &late, c).await,
            };
            if !finished {
                return false;
            }
            forget_unfinished(st, d, r.id);
        }
        true
    }

    /// A settled delivery id deduplicates the signal, not containment for individual
    /// merges. Check eligible waiting merges absent from the version and the negative
    /// cache. A task already in the version may still need its Released transition if a
    /// prior attempt stopped after recording the version.
    async fn reconciliation(
        &self,
        st: &PollState,
        d: &ProjectDelivery,
        delivery_id: &str,
        version: &str,
        waiting: &[Waiting],
        at: Option<OffsetDateTime>,
    ) -> Result<Reconciliation, ()> {
        let v = match self.store.get_version(d.project_id, version).await {
            Ok(Some(v)) => v,
            Ok(None) => return Ok(Reconciliation::default()),
            Err(e) => {
                (self.log)(format!("cannot read released versions: {e}"));
                return Err(());
            }
        };
        let excluded = st
            .stages
            .excluded_merges
            .get(&format!("{} {delivery_id}", d.project_id));
        let released = st.stages.released.get(&d.project_id);
        let compare = waiting
            .iter()
            .chain(released.into_iter().flatten())
            // Releases have a publication date. For an already applied tag (no date
            // from the list), keep the existing cutoff at its recorded version.
            .filter(|x| match at {
                Some(published) => x.merged_at <= published,
                None => x.recorded_at >= v.released_at,
            })
            .filter(|x| !v.task_ids.contains(&x.task))
            .filter(|x| excluded.is_none_or(|keys| !keys.contains(&merge_key(x))))
            .cloned()
            .collect();
        Ok(Reconciliation {
            compare,
            recorded: recorded_waiting(waiting, &v.task_ids, at),
        })
    }

    /// Applies a settled release's remaining transitions without duplicating its delivery
    /// id. Returns `true` when all eligible merges have been checked.
    #[allow(clippy::too_many_arguments)]
    async fn reconcile(
        &self,
        st: &mut PollState,
        run: &mut Run,
        w: &RepoWork,
        d: &ProjectDelivery,
        waiting: &mut Vec<Waiting>,
        late: &Reconciliation,
        c: Candidate,
    ) -> bool {
        let mut found = contained(
            &mut Gate {
                poller: self,
                st,
                run,
                repo: &w.repo,
                projects: &w.projects,
            },
            &late.compare,
            None,
            &c.sha,
            c.at,
        )
        .await;
        exclude_merges(
            st,
            format!("{} {}", d.project_id, c.delivery_id),
            &late.compare,
            &found.not_contained,
        );
        found.contained.extend(&late.recorded);
        if !found.contained.is_empty() {
            let signal = ReleaseSignal {
                project: d.project_id,
                version: c.version,
                sha: Some(c.sha),
                url: c.url,
                tasks: found.contained.iter().map(|t| TaskRef::Id(*t)).collect(),
                merge_shas: Vec::new(),
                source: SignalSource::Github,
                delivery_id: None,
            };
            if !self.applied(self.delivery.apply_release(signal).await) {
                return false;
            }
            note_released(st, d, waiting, &found.contained);
        }
        found.deferred.is_empty()
    }

    /// Forgets the tasks found not contained in `d`'s releases (`prefix` + id) that are no
    /// longer on the list.
    fn forget_checked(
        &self,
        st: &mut PollState,
        d: &ProjectDelivery,
        prefix: &str,
        listed: impl Iterator<Item = String>,
    ) {
        let start = format!("{} {prefix}", d.project_id);
        let keep: HashSet<String> = listed.map(|id| format!("{start}{id}")).collect();
        st.stages
            .excluded_merges
            .retain(|k, _| !k.starts_with(&start) || keep.contains(k));
    }

    /// Applies `d`'s new eligible tags from `list`, oldest commit first; `false` while one
    /// is left to finish.
    async fn tags_for(
        &self,
        st: &mut PollState,
        run: &mut Run,
        w: &RepoWork,
        d: &ProjectDelivery,
        waiting: &mut Vec<Waiting>,
        list: &[Tag],
    ) -> bool {
        // Releases after the oldest merge of a task waiting for Released, or of one at
        // Released that a new release may record (see `carries`).
        let Some(oldest) = waiting
            .iter()
            .chain(st.stages.released.get(&d.project_id).into_iter().flatten())
            .map(|x| x.merged_at)
            .min()
        else {
            return true;
        };
        let mut eligible: Vec<(&Tag, OffsetDateTime)> = Vec::new();
        // Tags already applied, with the waiting tasks they were never checked for.
        let mut late_tags: Vec<(&Tag, Reconciliation)> = Vec::new();
        self.forget_checked(st, d, "github:tag:", list.iter().map(|t| t.name.clone()));
        for t in list {
            if !tag_matches(d.tag_pattern.as_deref(), &t.name)
                || check_version(&t.name).is_err()
                || !hex(&t.commit.sha)
            {
                continue;
            }
            let delivery_id = format!("github:tag:{}", t.name);
            match self.store.signal_seen(d.project_id, &delivery_id).await {
                Ok(true) => {
                    match self
                        .reconciliation(st, d, &delivery_id, &t.name, waiting, None)
                        .await
                    {
                        Ok(late) if late.is_empty() => {}
                        Ok(late) => late_tags.push((t, late)),
                        Err(()) => return false,
                    }
                    continue;
                }
                Ok(false) => {}
                Err(e) => {
                    (self.log)(format!("cannot read the delivery log: {e}"));
                    return false;
                }
            }
            let sha = t.commit.sha.to_ascii_lowercase();
            let date_key = format!("{} {sha}", w.repo);
            if st.stages.missing.contains(&date_key) {
                continue;
            }
            let date = match st.stages.commit_dates.get(&date_key).copied() {
                Some(date) => date,
                None => match self.commit_of(st, run, w, &format!("/commits/{sha}")).await {
                    Lookup::Got(c) => match c.date() {
                        Some(date) => {
                            st.stages.commit_dates.insert(date_key, date);
                            date
                        }
                        None => {
                            st.stages.missing.insert(date_key);
                            continue;
                        }
                    },
                    Lookup::Missing => {
                        st.stages.missing.insert(date_key);
                        continue;
                    }
                    Lookup::Later => return false,
                },
            };
            if date + TAG_SLACK >= oldest {
                eligible.push((t, date));
            }
        }
        let candidate = |t: &Tag| Candidate {
            delivery_id: format!("github:tag:{}", t.name),
            version: t.name.clone(),
            sha: t.commit.sha.to_ascii_lowercase(),
            url: None,
            at: None,
        };
        for (t, mut late) in late_tags {
            let still_waiting = |task| waiting.iter().any(|y| y.task == task);
            late.compare.retain(|x| {
                still_waiting(x.task)
                    || st
                        .stages
                        .released
                        .get(&d.project_id)
                        .is_some_and(|r| r.iter().any(|y| y.task == x.task))
            });
            late.recorded.retain(|task| still_waiting(*task));
            if !late.is_empty()
                && !self
                    .reconcile(st, run, w, d, waiting, &late, candidate(t))
                    .await
            {
                return false;
            }
        }
        eligible.sort_by(|(a, x), (b, y)| x.cmp(y).then_with(|| a.name.cmp(&b.name)));
        for (t, _) in eligible {
            if !self.release_one(st, run, w, d, waiting, candidate(t)).await {
                return false;
            }
        }
        true
    }

    /// `GET /commits/{ref}`, in full (its body is wanted), under the cycle's cap.
    async fn commit_of(
        &self,
        st: &mut PollState,
        run: &mut Run,
        w: &RepoWork,
        path: &str,
    ) -> Lookup<Commit> {
        if run.left() == 0 {
            run.report.deferred += 1;
            return Lookup::Later;
        }
        st.fresh_next.insert(fresh_key(&w.repo, path));
        match self
            .send::<Commit>(st, run, &w.repo, &w.projects, path, true)
            .await
        {
            Some(Some(Fetched::Fresh { body, .. })) if hex(&body.sha) => Lookup::Got(body),
            Some(None) | Some(Some(Fetched::Fresh { .. })) => Lookup::Missing,
            _ => Lookup::Later,
        }
    }

    /// Checks `waiting` against one release and applies what it contains (see the module
    /// comment); `true` once the release is done with.
    async fn release_one(
        &self,
        st: &mut PollState,
        run: &mut Run,
        w: &RepoWork,
        d: &ProjectDelivery,
        waiting: &mut Vec<Waiting>,
        c: Candidate,
    ) -> bool {
        let checked_key = format!("{} {}", d.project_id, c.delivery_id);
        let excluded = st.stages.excluded_merges.get(&checked_key);
        // A previous attempt can have recorded membership without advancing the task.
        // Only the merges whose membership is unknown need compares.
        let recorded = match self.store.get_version(d.project_id, &c.version).await {
            Ok(v) => v.map(|v| v.task_ids).unwrap_or_default(),
            Err(e) => {
                (self.log)(format!("cannot read released versions: {e}"));
                return false;
            }
        };
        let todo: Vec<Waiting> = waiting
            .iter()
            .chain(st.stages.released.get(&d.project_id).into_iter().flatten())
            .filter(|x| !recorded.contains(&x.task))
            .filter(|x| excluded.is_none_or(|keys| !keys.contains(&merge_key(x))))
            .cloned()
            .collect();
        // Once the range compare was answered for this release, a retry only compares the
        // tasks it left open, one by one: with a low cap, repeating it would take the one
        // request left every cycle and no task would ever get its own compare.
        let previous = if st.stages.range_read.contains(&checked_key) {
            None
        } else {
            match self.store.latest_versions(d.project_id, 10).await {
                Ok(vs) => vs
                    .into_iter()
                    .filter(|v| v.version != c.version)
                    .find_map(|v| {
                        v.commit_sha
                            .filter(|s| hex(s))
                            .map(|s| (s.to_ascii_lowercase(), v.released_at))
                    }),
                Err(e) => {
                    (self.log)(format!("cannot read released versions: {e}"));
                    return false;
                }
            }
        };
        let mut found = contained(
            &mut Gate {
                poller: self,
                st,
                run,
                repo: &w.repo,
                projects: &w.projects,
            },
            &todo,
            previous.as_ref().map(|(s, at)| (s.as_str(), *at)),
            &c.sha,
            c.at,
        )
        .await;
        exclude_merges(st, checked_key.clone(), &todo, &found.not_contained);
        found
            .contained
            .extend(recorded_waiting(waiting, &recorded, c.at));
        if found.range_read {
            st.stages.range_read.insert(checked_key.clone());
        }
        let complete = found.deferred.is_empty();
        if found.contained.is_empty() && !complete {
            return false;
        }
        // The version records every task it contains; those waiting for Released move, those
        // at Released already stay where they are.
        let signal = ReleaseSignal {
            project: d.project_id,
            version: c.version,
            sha: Some(c.sha),
            url: c.url,
            tasks: found.contained.iter().map(|t| TaskRef::Id(*t)).collect(),
            merge_shas: Vec::new(),
            source: SignalSource::Github,
            delivery_id: complete.then_some(c.delivery_id),
        };
        if !self.applied(self.delivery.apply_release(signal).await) {
            return false;
        }
        note_released(st, d, waiting, &found.contained);
        // What was found not contained stays known (see `forget_checked`): a task whose
        // merge is recorded later is checked against this release without them.
        if complete {
            st.stages.range_read.remove(&checked_key);
        }
        complete
    }
}

/// Drops release `id` from the releases `d` keeps in hand (it is finished, settled or
/// cannot be read).
fn forget_unfinished(st: &mut PollState, d: &ProjectDelivery, id: i64) {
    if let Some(kept) = st.stages.unfinished.get_mut(&d.project_id) {
        kept.remove(&id);
    }
}

/// Moves the tasks of `waiting` a release just moved to Released over to the project's
/// tasks at Released, so a later release in the same list is checked for them and records
/// them when it contains them.
fn note_released(
    st: &mut PollState,
    d: &ProjectDelivery,
    waiting: &mut Vec<Waiting>,
    contained: &[TaskId],
) {
    let (moved, left): (Vec<Waiting>, Vec<Waiting>) = std::mem::take(waiting)
        .into_iter()
        .partition(|x| contained.contains(&x.task));
    *waiting = left;
    if d.last_stage()
        .is_some_and(|last| last >= DeliveryStage::Deployed)
    {
        st.stages
            .released
            .entry(d.project_id)
            .or_default()
            .extend(moved);
    }
}

/// The tasks of `d`'s project at Released that still wait for Deployed (open, with stages
/// that reach Deployed; `in_flight` holds only open tasks before their last stage), with
/// their merge commits.
fn released_waiting(in_flight: &[InFlight], d: &ProjectDelivery) -> Vec<Waiting> {
    let released: HashSet<TaskId> = in_flight
        .iter()
        .filter(|f| f.task.delivery_stage == Some(DeliveryStage::Released))
        .map(|f| f.task.id)
        .collect();
    waiting_for(in_flight, d, DeliveryStage::Deployed)
        .into_iter()
        .filter(|x| released.contains(&x.task))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_prefixes() {
        assert!(tag_matches(None, "anything"));
        assert!(tag_matches(Some(""), "anything"));
        assert!(tag_matches(Some("v*"), "v1.2.0"));
        assert!(!tag_matches(Some("v*"), "web-v1.2.0"));
        assert!(tag_matches(Some("web-v*"), "web-v2.0.0"));
        assert!(!tag_matches(Some("web-v*"), "api-v2.0.0"));
        assert!(tag_matches(Some("*"), "x"));
        assert!(tag_matches(Some("stable"), "stable"));
        assert!(!tag_matches(Some("stable"), "stable-2"));
    }

    #[test]
    fn a_follower_waits_with_the_commit_its_parent_landed() {
        use crate::domain::{DeliveryStage, PrState, ProjectDelivery};
        use crate::service::delivery::landing::tests::{T0, pr};
        use crate::store::InFlight;
        let mut task = crate::service::autonomy::text::tests::task("child");
        task.delivery_stage = Some(DeliveryStage::Merged);
        let mut delivery = ProjectDelivery {
            project_id: task.project_id,
            stages: Vec::new(),
            repo: Some("acme/web".into()),
            github_enabled: true,
            release_source: crate::domain::ReleaseSource::GithubReleases,
            tag_pattern: None,
            deploy_source: crate::domain::DeploySource::GithubDeployments,
            required_environment: "production".into(),
            updated_at: T0,
        };
        delivery.stages = vec![
            DeliveryStage::InPr,
            DeliveryStage::Merged,
            DeliveryStage::Released,
        ];
        // The child's own merge commit is `sha2` (into its parent's branch); the parent was
        // squash-merged as `abc123`, which the child's Merged stage recorded.
        let mut child = pr(2, "b", "a", PrState::Merged, Some(0));
        child.merge_commit_sha = Some("0002".into());
        let f = InFlight {
            task,
            pr: child,
            delivery: delivery.clone(),
            waiting_since: T0,
            merged_sha: Some("abc123".into()),
        };
        let waiting = waiting_for(&[f], &delivery, DeliveryStage::Released);
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0].merge_sha, "abc123");
    }
}
