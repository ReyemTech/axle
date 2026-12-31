//! The GitHub adapter. This is the only place GitHub's HTTP details live; the engine's
//! neutral types never name them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;

use super::forge::{
    Capabilities, Forge, KnownHead, KnownHeads, ListedFiles, ObserveError, ReleaseList,
    RepoObservation,
};
use super::model::{
    ChangedFile, DeployState, DeploymentSeen, ForgeKind, ForgeRepo, PrSnapshot, ReleaseSeen,
};
use crate::clock::Clock;
use crate::delivery::github::api::PrFile;
use crate::delivery::github::credentials::GithubCredentials;
use crate::delivery::links::RepoRef;
use crate::delivery::patch::{self, FilePatch};
use crate::store::MAX_PR_FILES;

mod map;
mod query;
pub mod releases;
pub mod stacks;
pub mod transport;
pub mod webhook;

#[doc(hidden)]
pub use query::{ONE_PR_QUERY, OPEN_PRS_QUERY, THREADS_QUERY};
#[doc(hidden)]
pub use query::{ONE_PR_QUEUE_QUERY, OPEN_PRS_QUEUE_QUERY};

use transport::Transport;

/// The merge-group commit's checks (`MERGE_GROUP_CHECKS_QUERY`).
#[derive(Debug, Deserialize)]
struct MergeGroupCommit {
    repository: Option<MergeGroupRepository>,
}

#[derive(Debug, Deserialize)]
struct MergeGroupRepository {
    object: Option<MergeQueueCommit>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MergeQueueCommit {
    status_check_rollup: Option<MergeQueueRollup>,
}

#[derive(Debug, Deserialize)]
struct MergeQueueRollup {
    #[serde(default)]
    contexts: MergeQueueContexts,
}

#[derive(Debug, Default, Deserialize)]
struct MergeQueueContexts {
    #[serde(default)]
    nodes: Vec<Option<MergeQueueCheck>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MergeQueueCheck {
    #[serde(rename = "__typename", default)]
    typename: String,
    name: Option<String>,
    conclusion: Option<String>,
    summary: Option<String>,
    check_suite: Option<MergeQueueSuite>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MergeQueueSuite {
    workflow_run: Option<MergeQueueRun>,
}

#[derive(Debug, Deserialize)]
struct MergeQueueRun {
    url: Option<String>,
}

/// The checks of one commit, read by its oid: GitHub deletes a failed merge group's
/// `gh-readonly-queue/…` branch, but the commit (the removal's `beforeCommit`) stays readable.
const MERGE_GROUP_CHECKS_QUERY: &str = "query($owner:String!,$name:String!,$sha:GitObjectID!){repository(owner:$owner,name:$name){object(oid:$sha){... on Commit{statusCheckRollup{contexts(first:100){nodes{__typename ... on CheckRun{name conclusion summary checkSuite{workflowRun{url}}}}}}}}}}";

fn first_failed_test(summary: &str) -> Option<String> {
    summary.lines().find_map(|line| {
        let line = line.trim().trim_start_matches(['-', '*', ' ']);
        let lower = line.to_ascii_lowercase();
        let looks_failed = (lower.contains("failed") || lower.contains("panic"))
            && (lower.contains("test") || lower.contains("panicked at") || line.contains("::"));
        looks_failed.then(|| line.chars().take(200).collect())
    })
}

/// Up to five failing check runs of the merge-group commit: their names, the first failed
/// test in their summaries, and the first one's workflow run.
fn failing_merge_group_jobs(data: MergeGroupCommit) -> MergeGroupFailure {
    let failures: Vec<_> = data
        .repository
        .and_then(|repo| repo.object)
        .and_then(|commit| commit.status_check_rollup)
        .into_iter()
        .flat_map(|rollup| rollup.contexts.nodes)
        .flatten()
        .filter(|check| {
            check.typename == "CheckRun" && check.conclusion.as_deref() == Some("FAILURE")
        })
        .take(5)
        .collect();
    let jobs = failures
        .iter()
        .filter_map(|check| check.name.as_ref())
        .map(|name| name.chars().take(120).collect())
        .collect();
    let failed_test = failures
        .iter()
        .filter_map(|check| check.summary.as_deref())
        .find_map(first_failed_test);
    let run_url = failures.first().and_then(|check| {
        check
            .check_suite
            .as_ref()?
            .workflow_run
            .as_ref()?
            .url
            .clone()
    });
    (jobs, failed_test, run_url)
}

/// Failing job names, the first failed test, and the run's URL.
type MergeGroupFailure = (Vec<String>, Option<String>, Option<String>);

/// How one `GithubForge` talks to GitHub.
#[derive(Debug, Clone)]
pub struct GithubForgeOptions {
    /// Requests in flight at once on this credential.
    pub concurrency: usize,
    /// The share of the remaining rate budget the engine may spend per window until the
    /// first `Transport::set_percents` (`delivery.github_budget_percent`); `None` is no cap.
    pub budget_percent: Option<u8>,
}

/// A settled deployment status and its URL.
type SettledDeploy = (DeployState, Option<String>);

/// The GitHub adapter. Each repository is read with the credential its provider resolves
/// for it (an App installation, a stored or env token); the transport keeps one lane of
/// permits, backoff and budget per credential.
pub struct GithubForge {
    transport: Transport,
    host: String,
    clock: Arc<dyn Clock>,
    /// Where the next `observe_repo` of a repository (keyed by its lowercased path) goes on
    /// from, after a pass stopped at the page cap. In memory: a restart only restarts the
    /// rotation.
    cursors: Mutex<HashMap<String, String>>,
    /// Per repository, the cursor the last `observe_repo` started from, for `rewind`.
    rewind_to: Mutex<HashMap<String, Option<String>>>,
    /// Settled deployment statuses (success, or failed for good), keyed by the lowercased
    /// repository path and the deployment id: a settled status is not read again. In memory.
    deploy_states: Mutex<HashMap<(String, i64), SettledDeploy>>,
    /// Per lowercased repository path and lowercased environment filter (empty for none),
    /// the deployment whose status was read last: the next read for that environment goes
    /// on after it, so deployments past the per-read cap are reached in turn. Keyed by
    /// environment too, because each environment reads its own filtered list.
    deploy_cursors: Mutex<HashMap<(String, String), i64>>,
    /// Per lowercased repository path, until when its PRs are read without the merge-queue
    /// fields, after GitHub refused them (`queue_refused`). In memory.
    queue_off: Mutex<HashMap<String, time::OffsetDateTime>>,
}

impl GithubForge {
    /// Times this forge's GitHub requests into `metrics` (`axl_github_request_seconds`).
    pub fn with_metrics(mut self, metrics: Arc<crate::metrics::Metrics>) -> Self {
        self.transport.metrics = Some(metrics);
        self
    }

    pub fn new(
        api_url: String,
        read: Arc<dyn GithubCredentials>,
        clock: Arc<dyn Clock>,
        opts: GithubForgeOptions,
    ) -> Self {
        let host = github_host(&api_url);
        let transport = Transport::new(
            api_url,
            read,
            clock.clone(),
            opts.concurrency,
            opts.budget_percent,
        );
        Self {
            transport,
            host,
            clock,
            cursors: Mutex::new(HashMap::new()),
            rewind_to: Mutex::new(HashMap::new()),
            deploy_states: Mutex::new(HashMap::new()),
            deploy_cursors: Mutex::new(HashMap::new()),
            queue_off: Mutex::new(HashMap::new()),
        }
    }

    pub fn transport(&self) -> &Transport {
        &self.transport
    }

    /// The host this forge's repositories carry.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Reads a file from an immutable commit. Public repositories can be read without a
    /// configured credential; private repositories still require an App or PAT.
    pub async fn read_file_at(
        &self,
        repo: &crate::delivery::links::RepoRef,
        commit: &str,
        path: &str,
        max_bytes: usize,
    ) -> Result<crate::delivery::github::registry::ForgeFile, ObserveError> {
        crate::delivery::github::registry::read_file(&self.transport, repo, commit, path, max_bytes)
            .await
    }

    /// Lists a commit's tree recursively. A truncated or over-limit answer is an error so
    /// callers never mistake a partial tree for a complete snapshot.
    pub async fn list_tree_at(
        &self,
        repo: &crate::delivery::links::RepoRef,
        commit: &str,
        max_entries: usize,
    ) -> Result<Vec<crate::delivery::github::registry::TreeEntry>, ObserveError> {
        crate::delivery::github::registry::list_tree(&self.transport, repo, commit, max_entries)
            .await
    }

    /// Lists one directory at an immutable commit, bounded independently of repo size.
    pub async fn list_directory_at(
        &self,
        repo: &crate::delivery::links::RepoRef,
        commit: &str,
        path: &str,
        max_entries: usize,
    ) -> Result<Vec<crate::delivery::github::registry::TreeEntry>, ObserveError> {
        crate::delivery::github::registry::list_directory(
            &self.transport,
            repo,
            commit,
            path,
            max_entries,
        )
        .await
    }
}

impl super::status::BudgetSource for GithubForge {
    fn budgets(&self) -> Vec<super::status::CredentialBudget> {
        self.transport.budgets()
    }
}

/// How long a failed patch read is carried before an open PR at the same head reads its
/// files again. About one reconcile interval, so a PR whose files read keeps failing costs
/// one read per interval, not one per pass.
pub const PATCH_RETRY_AFTER: time::Duration = time::Duration::minutes(10);

/// Pages of a pull request's files read before the patch is called unknown (3 000 files).
const MAX_FILE_PAGES: u32 = 30;
const MAX_MERGE_PATCH_BYTES: usize = 2 * 1024 * 1024;
const MAX_MERGE_HUNK_FILES: usize = 300;
const MAX_MERGE_HUNK_LINES: u32 = 20_000;

/// A listed file set from a pre-hunks snapshot must be fetched again once.
fn known_files_have_hunks(files: Option<&ListedFiles>) -> bool {
    files.is_none_or(|files| files.hunks.is_some())
}

/// One read of a pull request's files.
struct FilesRead {
    /// `None` when a file's patch is unknown or the list ran past `MAX_FILE_PAGES`.
    hash: Option<String>,
    /// The leading files naming at most `MAX_PR_FILES` paths, renames with their old path.
    files: Vec<ChangedFile>,
    /// `files` is every file the PR changes.
    complete: bool,
    /// The changed hunks from the files' patches (`delivery::hunks::from_patches`).
    hunks: crate::delivery::hunks::HunkSet,
}

/// The part of `GET /repos/{o}/{r}/pulls/{n}` the head check reads.
#[derive(Deserialize)]
struct PrHead {
    head: PrHeadRef,
    base: PrBaseRef,
}

#[derive(Deserialize)]
struct PrHeadRef {
    sha: String,
}

#[derive(Deserialize)]
struct PrBaseRef {
    #[serde(rename = "ref")]
    name: String,
}

impl GithubForge {
    fn repo_ref(repo: &ForgeRepo) -> Result<RepoRef, ObserveError> {
        RepoRef::parse(&repo.path).ok_or(ObserveError::NotFound)
    }

    /// The patch hash of `number` at `head_sha` against `target_branch`, read from its
    /// files, with the files as GitHub lists them (renames with their old path, cut at
    /// `MAX_PR_FILES`). The hash is `None` when any file's patch is unknown or the list is
    /// longer than we read. `None` in all when the head or target branch is no longer the
    /// snapshot's once the files are read (a push or retarget before or during the read
    /// lists another head's files).
    async fn fetch_patch_hash(
        &self,
        r: &RepoRef,
        number: i64,
        head_sha: &str,
        target_branch: &str,
    ) -> Result<Option<FilesRead>, ObserveError> {
        let read = self.read_files(r, number).await?;
        let path = format!("/repos/{}/{}/pulls/{number}", r.owner, r.name);
        let (pr, _): (PrHead, _) = self.transport.rest_get(r, &path).await?;
        let same = pr.head.sha == head_sha && pr.base.name == target_branch;
        Ok(same.then_some(read))
    }

    /// The patch hash of `number`'s files as GitHub lists them now, and the leading files
    /// that name at most `MAX_PR_FILES` paths, a rename's old path included (`complete` when
    /// that is all of them).
    async fn read_files(&self, r: &RepoRef, number: i64) -> Result<FilesRead, ObserveError> {
        let mut digests = Vec::new();
        let mut files: Vec<ChangedFile> = Vec::new();
        let mut hunks = crate::delivery::hunks::HunkSet::default();
        // Paths `files` names (a rename names two), at most `MAX_PR_FILES`.
        let mut names = 0;
        let mut full = false;
        let mut page = 1;
        for _ in 0..MAX_FILE_PAGES {
            let path = format!(
                "/repos/{}/{}/pulls/{number}/files?per_page=100&page={page}",
                r.owner, r.name
            );
            let (got, next): (Vec<PrFile>, _) = self.transport.rest_get(r, &path).await?;
            digests.extend(got.iter().map(|f| {
                patch::file_digest(&FilePatch {
                    filename: &f.filename,
                    previous_filename: f.previous_filename.as_deref(),
                    status: f.status.as_deref(),
                    patch: f.patch.as_deref(),
                })
            }));
            // GitHub does not expose the merge-base SHA for these patches. Keep their
            // HunkSet base unknown; consumers may compare ranges only when both sets name
            // the same known base, so these cannot be mixed with hook ranges.
            let page_hunks = crate::delivery::hunks::from_patches(
                &got.iter()
                    .map(|f| crate::delivery::hunks::PatchFile {
                        filename: &f.filename,
                        previous_filename: f.previous_filename.as_deref(),
                        status: f.status.as_deref(),
                        patch: f.patch.as_deref(),
                    })
                    .collect::<Vec<_>>(),
                false,
            );
            hunks.truncated |= page_hunks.truncated;
            hunks.files.extend(page_hunks.files);
            for f in got {
                // A rename counts its old path too; a pair is kept whole or left out.
                let need = 1 + usize::from(f.previous_filename.is_some());
                if full || names + need > MAX_PR_FILES {
                    full = true;
                    continue;
                }
                names += need;
                files.push(ChangedFile {
                    path: f.filename,
                    additions: f.additions,
                    deletions: f.deletions,
                    change: f.status.unwrap_or_default(),
                    previous_path: f.previous_filename,
                });
            }
            match next {
                Some(n) => page = n,
                None => {
                    return Ok(FilesRead {
                        hash: patch::patch_hash(&digests),
                        complete: !full,
                        files,
                        hunks: crate::delivery::hunks::cap(hunks),
                    });
                }
            }
        }
        hunks.truncated = true;
        Ok(FilesRead {
            hash: None,
            files,
            complete: false,
            hunks: crate::delivery::hunks::cap(hunks),
        })
    }

    /// Follows `pr`'s `reviewThreads` cursor, appending each later page to its threads, for
    /// at most `MAX_THREAD_PAGES` pages in all. The threads are complete (`Conn::is_complete`)
    /// once every page is read. A page that fails for this PR alone (`NotFound`, `Transient`,
    /// `Query`, `Decode`) stops the read and leaves the threads incomplete, as do the page cap
    /// and a PR that is gone; a limit, the budget or a credential error fails the snapshot.
    async fn read_threads(&self, r: &RepoRef, pr: &mut query::GqlPr) -> Result<(), ObserveError> {
        let mut pages = 1;
        while pr.review_threads.page_info.has_next_page && pages < query::MAX_THREAD_PAGES {
            let Some(after) = pr.review_threads.page_info.end_cursor.clone() else {
                break;
            };
            let read = self
                .transport
                .graphql::<query::ThreadsData>(
                    r,
                    query::THREADS_QUERY,
                    json!({"owner": r.owner, "name": r.name, "n": pr.number, "after": after}),
                )
                .await;
            let data = match read {
                Ok(d) => d,
                Err(
                    ObserveError::NotFound
                    | ObserveError::Transient(_)
                    | ObserveError::Query { .. }
                    | ObserveError::Decode,
                ) => break,
                Err(e) => return Err(e),
            };
            let Some(next) = data
                .repository
                .and_then(|repo| repo.pull_request)
                .map(|p| p.review_threads)
            else {
                break;
            };
            pr.review_threads.nodes.extend(next.nodes);
            pr.review_threads.total_count = next.total_count;
            pr.review_threads.page_info = next.page_info;
            pages += 1;
        }
        Ok(())
    }

    /// A PR whose head and target branch are the recorded ones carries the recorded patch
    /// hash and file list. An open PR whose head moved or that was retargeted (or was never
    /// recorded, or recorded without its file list) reads its files; a closed or merged one
    /// leaves the hash unknown, since the recorded hash describes another patch. A files read
    /// that fails for this PR alone (`NotFound`, `Transient`, `Query`, `Decode`) leaves the
    /// hash unknown and records when it failed (`patch_failed_at`), so one bad PR does not
    /// stall its repository; a limit, the budget or a credential error fails the snapshot. A
    /// recorded failure is carried for `PATCH_RETRY_AFTER`, then an open PR reads its files
    /// again, so a hash lost to a transient error comes back once the forge recovers. A hash
    /// unknown by nature (a missing patch, too many files) records no failure and is carried
    /// like a read one. The base SHA is not compared: it is the target branch's tip, which
    /// moves on every merge into it without changing the PR's merge-base diff, so comparing
    /// it would re-read every open PR's files after each merge.
    ///
    /// The file list read (or carried) replaces the query's first page in the snapshot,
    /// marked `files_listed`, so a later observation at the same head carries it whole: a
    /// PR linked to a task after it was first seen still reserves every file, renames with
    /// their old path.
    ///
    /// A merged PR without a recorded list lists its files when the query's page is cut or
    /// names a rename or copy; a transient failure of that read fails the snapshot, so the
    /// merge is read again rather than recorded from the query's page.
    ///
    /// The review threads past the query's first page are read first (`read_threads`), so
    /// a PR with more than one page of threads is complete once every page is read.
    async fn snapshot(
        &self,
        r: &RepoRef,
        repo: &ForgeRepo,
        mut pr: query::GqlPr,
        default_branch: Option<&str>,
        known: Option<&KnownHead>,
    ) -> Result<PrSnapshot, ObserveError> {
        self.read_threads(r, &mut pr).await?;
        let pr = &pr;
        let now = self.clock.now();
        let recorded = known.filter(|k| {
            k.head_sha == pr.head_ref_oid
                && k.target_branch.as_deref() == Some(pr.base_ref_name.as_str())
        });
        let open = pr.state == "OPEN";
        // A merge whose files run past the query's first page, or that renames or copies a
        // file (the query names only the new path), has them listed unless the recorded head
        // already holds a list, so its merge record (`delivery_merges`) links fix-forwards on
        // every file and on a renamed file's old path. The recorded patch hash is kept; none
        // is read, since no decision reads a merged change's patch.
        let merged_unlisted = pr.state == "MERGED"
            && (!pr.files.is_complete()
                || pr
                    .files
                    .nodes
                    .iter()
                    .flatten()
                    .any(|f| matches!(f.change_type.as_deref(), Some("RENAMED" | "COPIED"))));
        let carried = recorded.filter(|k| {
            let listed = !merged_unlisted || k.files.is_some();
            let has_hunks = known_files_have_hunks(k.files.as_ref());
            // A list stored before line counts were kept holds 0/0 for every file; read it again.
            let zero_counts = (open || merged_unlisted)
                && k.files.as_ref().is_some_and(|l| {
                    !l.files.is_empty()
                        && l.files.iter().all(|f| f.additions == 0 && f.deletions == 0)
                });
            listed
                && has_hunks
                && !zero_counts
                && match (&k.patch_hash, k.patch_failed_at) {
                    (None, Some(failed)) => !open || now - failed < PATCH_RETRY_AFTER,
                    _ => !open || k.files.is_some(),
                }
        });
        let kept_hash = || {
            let hash = recorded.and_then(|k| k.patch_hash.clone());
            let failed = recorded
                .and_then(|k| k.patch_failed_at)
                .filter(|_| hash.is_none());
            (hash, failed)
        };
        let (hash, failed_at, files) = match carried {
            Some(k) => (
                k.patch_hash.clone(),
                k.patch_failed_at.filter(|_| k.patch_hash.is_none()),
                k.files.clone(),
            ),
            None if open => match self
                .fetch_patch_hash(r, pr.number, &pr.head_ref_oid, &pr.base_ref_name)
                .await
            {
                Ok(Some(read)) => (
                    read.hash,
                    None,
                    Some(ListedFiles {
                        files: read.files,
                        complete: read.complete,
                        hunks: Some(read.hunks),
                    }),
                ),
                Ok(None) => (None, None, None),
                Err(
                    ObserveError::NotFound
                    | ObserveError::Transient(_)
                    | ObserveError::Query { .. }
                    | ObserveError::Decode,
                ) => (None, Some(now), None),
                Err(e) => return Err(e),
            },
            None if merged_unlisted => match self
                .fetch_patch_hash(r, pr.number, &pr.head_ref_oid, &pr.base_ref_name)
                .await
            {
                Ok(Some(read)) => {
                    let (hash, failed) = kept_hash();
                    (
                        hash,
                        failed,
                        Some(ListedFiles {
                            files: read.files,
                            complete: read.complete,
                            hunks: Some(read.hunks),
                        }),
                    )
                }
                // A transient failure fails the snapshot, so the merge is not stored (and
                // recorded) with the query's first page as final: the item is retried and
                // lists the files then. A failure that would only repeat (the PR gone, a
                // refused query, an undecodable list) keeps the query's page, without old
                // paths and `files_complete` false when it is cut, so one bad PR does not
                // stall its repository.
                Err(e @ ObserveError::Transient(_)) => return Err(e),
                Ok(None)
                | Err(ObserveError::NotFound | ObserveError::Query { .. } | ObserveError::Decode) =>
                {
                    let (hash, failed) = kept_hash();
                    (hash, failed, None)
                }
                Err(e) => return Err(e),
            },
            None => (None, None, None),
        };
        let mut snap = map::to_snapshot(
            repo,
            pr,
            default_branch,
            hash,
            now,
            &self.transport.served_by(r),
        );
        if let Some(removal) = snap
            .merge_queue
            .as_mut()
            .and_then(|view| view.removed.as_mut())
            && removal.reason.as_deref().is_some_and(|reason| {
                ["CI_FAILURE", "FAILED_CHECKS"]
                    .iter()
                    .any(|known| reason.eq_ignore_ascii_case(known))
            })
            && let Some(sha) = removal.group_sha.clone()
        {
            (removal.failed_jobs, removal.failed_test, removal.run_url) =
                self.failed_merge_group_jobs(r, &sha).await;
        }
        snap.change.patch_failed_at = failed_at;
        // The listed files (renames with their old path) replace the query's first page.
        if let Some(listed) = files {
            snap.change.files = listed.files;
            snap.change.files_complete = listed.complete;
            snap.change.files_listed = true;
            snap.change.hunks = listed.hunks;
        }
        if snap.change.state == crate::delivery::engine::model::CrState::Merged
            && snap.change.default_branch.as_deref() == Some(snap.change.target_branch.as_str())
            && let Some(sha) = snap.change.merge_commit_sha.as_deref()
        {
            let path = format!("/repos/{}/{}/commits/{sha}", r.owner, r.name);
            if let Ok(patch) = self
                .transport
                .rest_text(r, &path, MAX_MERGE_PATCH_BYTES)
                .await
            {
                let parsed = crate::delivery::hunks::new_ranges_by_file(&patch);
                let line_count = parsed
                    .iter()
                    .flat_map(|(_, ranges)| ranges)
                    .map(|(start, end)| end.saturating_sub(*start).saturating_add(1))
                    .fold(0u32, u32::saturating_add);
                if parsed.len() <= MAX_MERGE_HUNK_FILES && line_count <= MAX_MERGE_HUNK_LINES {
                    let mut ranges = Vec::new();
                    for (file, file_ranges) in parsed {
                        for (start_line, end_line) in file_ranges {
                            ranges.push(crate::store::DeliveryMergeHunkRange {
                                path: file.clone(),
                                start_line,
                                end_line,
                            });
                        }
                    }
                    snap.change.merge_hunks = Some(ranges);
                }
                snap.change.merge_base_hunks = merge_base_hunks(&patch);
            }
        }
        Ok(snap)
    }
}

/// The base-side changed ranges of a merge commit's patch, keyed by each file's path before
/// the merge (`hunks::parse_diff`, unwidened); `None` past the same caps as the new side.
fn merge_base_hunks(patch: &str) -> Option<Vec<crate::store::DeliveryMergeHunkRange>> {
    let files = crate::delivery::hunks::parse_diff(patch);
    let lines = files
        .iter()
        .flat_map(|f| &f.ranges)
        .map(|(start, end)| end.saturating_sub(*start).saturating_add(1))
        .fold(0u32, u32::saturating_add);
    if files.len() > MAX_MERGE_HUNK_FILES || lines > MAX_MERGE_HUNK_LINES {
        return None;
    }
    let ranges: Vec<_> = files
        .into_iter()
        .flat_map(|f| {
            let path = f.old_path.unwrap_or(f.path);
            f.ranges.into_iter().map(move |(start_line, end_line)| {
                crate::store::DeliveryMergeHunkRange {
                    path: path.clone(),
                    start_line,
                    end_line,
                }
            })
        })
        .collect();
    Some(
        crate::store::unique_hunk_ranges(&ranges)
            .into_iter()
            .cloned()
            .collect(),
    )
}

/// How long a repository whose merge-queue fields GitHub refused is read without them
/// before they are asked for again (an App's new permission accepted meanwhile).
pub const QUEUE_RETRY_AFTER: time::Duration = time::Duration::hours(1);

/// Whether `e` is GitHub refusing the `Mq` fragment's fields: a missing permission on one of
/// them, or a query error naming one (a server without merge queues).
pub fn queue_refused(e: &ObserveError) -> bool {
    let names = |t: &str| query::QUEUE_FIELD_WORDS.iter().any(|w| t.contains(w));
    match e {
        ObserveError::MissingPermission {
            permission: Some(p),
            ..
        } => names(p),
        ObserveError::Query { messages } => messages.iter().any(|m| names(m)),
        _ => false,
    }
}

impl GithubForge {
    /// Names failing jobs of the merge-group commit `sha` the queue tested. GitHub's
    /// timeline removal has no check details; a bounded GraphQL lookup is best effort only.
    async fn failed_merge_group_jobs(&self, repo: &RepoRef, sha: &str) -> MergeGroupFailure {
        self.transport
            .graphql::<MergeGroupCommit>(
                repo,
                MERGE_GROUP_CHECKS_QUERY,
                json!({ "owner": repo.owner, "name": repo.name, "sha": sha }),
            )
            .await
            .map_or_else(|_| (Vec::new(), None, None), failing_merge_group_jobs)
    }

    /// One PR read: `with_queue` (the query with the `Mq` fragment) unless GitHub refused
    /// the merge-queue fields for this repository within `QUEUE_RETRY_AFTER`, then `plain`.
    /// A refusal is remembered and the read is sent again as `plain`, so a credential
    /// without merge-queue access reads PRs as before, without the queue view.
    async fn read_prs<T: serde::de::DeserializeOwned>(
        &self,
        r: &RepoRef,
        with_queue: &str,
        plain: &str,
        vars: serde_json::Value,
    ) -> Result<T, ObserveError> {
        let key = r.to_string().to_ascii_lowercase();
        let now = self.clock.now();
        let off = self
            .queue_off
            .lock()
            .unwrap()
            .get(&key)
            .is_some_and(|until| now < *until);
        if !off {
            match self.transport.graphql(r, with_queue, vars.clone()).await {
                Err(e) if queue_refused(&e) => {
                    self.queue_off
                        .lock()
                        .unwrap()
                        .insert(key, now + QUEUE_RETRY_AFTER);
                }
                other => return other,
            }
        }
        self.transport.graphql(r, plain, vars).await
    }
}

#[async_trait]
impl Forge for GithubForge {
    fn kind(&self) -> ForgeKind {
        ForgeKind::Github
    }

    fn host(&self) -> &str {
        &self.host
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            batch_observe: true,
            required_checks: true,
            review_threads: true,
            exact_merge_method: false,
        }
    }

    /// Reads up to `MAX_PAGES` pages of open PRs, newest first. A pass that stops at the cap
    /// is `truncated` and keeps its end cursor, so the next pass of the repository goes on
    /// from there; a pass that reaches the last page clears it, so the next one starts at
    /// the top. Over a few passes every open PR is read. A pass that went on from a kept
    /// cursor is `truncated` too, even when it reaches the last page: it did not list the
    /// PRs before the cursor, so it is no proof that a PR it did not list has left the open
    /// list (`Store::open_snapshots_by_branch`). A kept cursor GitHub rejects is dropped and
    /// the pass starts at the top.
    ///
    /// A pass that fails part-way (a limit, the budget, a failed page) returns the PRs it
    /// finished with the error in `stopped`, and keeps the cursor past the last page it
    /// finished, so the next pass re-reads only the unfinished page and on. It returns the
    /// error itself when it finished no PR.
    async fn observe_repo(
        &self,
        repo: &ForgeRepo,
        known: &KnownHeads,
    ) -> Result<RepoObservation, ObserveError> {
        let r = Self::repo_ref(repo)?;
        let key = repo.path.to_ascii_lowercase();
        let mut cursor = self.cursors.lock().unwrap().get(&key).cloned();
        self.rewind_to
            .lock()
            .unwrap()
            .insert(key.clone(), cursor.clone());
        // The cursor past the last page whose PRs are all in `snapshots`.
        let mut done = cursor.clone();
        let mut snapshots = Vec::new();
        let mut truncated = false;
        // Whether the pass went on from a kept cursor GitHub accepted.
        let mut resumed = cursor.is_some();
        let pass: Result<(), ObserveError> = async {
            let mut from_kept = cursor.is_some();
            let mut page = 1;
            while page <= query::MAX_PAGES {
                // The page's PRs are turned into snapshots one at a time after it is read:
                // each records when this read started, which its data is at least as new as.
                let started = self.clock.now();
                let read = self
                    .read_prs(
                        &r,
                        query::OPEN_PRS_QUEUE_QUERY,
                        query::OPEN_PRS_QUERY,
                        json!({"owner": r.owner, "name": r.name,
                               "first": query::PR_PAGE, "after": cursor}),
                    )
                    .await;
                let data: query::OpenData = match read {
                    // A stale kept cursor: start this pass at the top instead.
                    Err(ObserveError::Query { .. }) if from_kept => {
                        from_kept = false;
                        resumed = false;
                        cursor = None;
                        done = None;
                        continue;
                    }
                    other => other?,
                };
                from_kept = false;
                let repo_data = data.repository.ok_or(ObserveError::NotFound)?;
                let main = repo_data
                    .default_branch_ref
                    .as_ref()
                    .and_then(|branch_ref| map::main_view(branch_ref, repo_data.rulesets.as_ref()));
                let default_branch = repo_data.default_branch_ref.map(|b| b.name);
                let query::PrPage { page_info, nodes } = repo_data.pull_requests;
                for pr in nodes.into_iter().flatten() {
                    let k = known.get(&pr.number);
                    let mut snap = self
                        .snapshot(&r, repo, pr, default_branch.as_deref(), k)
                        .await?;
                    snap.main = main.clone();
                    snap.read_started_at = Some(started);
                    snap.mark_full_read(started);
                    snapshots.push(snap);
                }
                if !page_info.has_next_page {
                    done = None;
                    return Ok(());
                }
                if page == query::MAX_PAGES {
                    truncated = true;
                }
                cursor = page_info.end_cursor;
                done = cursor.clone();
                page += 1;
            }
            Ok(())
        }
        .await;
        {
            let mut kept = self.cursors.lock().unwrap();
            match done {
                Some(c) => kept.insert(key, c),
                None => kept.remove(&key),
            };
        }
        match pass {
            Ok(()) => Ok(RepoObservation {
                snapshots,
                truncated: truncated || resumed,
                stopped: None,
            }),
            Err(e) if snapshots.is_empty() => Err(e),
            Err(e) => Ok(RepoObservation {
                snapshots,
                truncated: false,
                stopped: Some(e),
            }),
        }
    }

    fn rewind(&self, repo: &ForgeRepo) {
        let key = repo.path.to_ascii_lowercase();
        let Some(before) = self.rewind_to.lock().unwrap().remove(&key) else {
            return;
        };
        let mut kept = self.cursors.lock().unwrap();
        match before {
            Some(c) => kept.insert(key, c),
            None => kept.remove(&key),
        };
    }

    async fn observe_one(
        &self,
        repo: &ForgeRepo,
        number: i64,
        known: Option<&KnownHead>,
    ) -> Result<Option<PrSnapshot>, ObserveError> {
        let r = Self::repo_ref(repo)?;
        let started = self.clock.now();
        let data: query::OneData = self
            .read_prs(
                &r,
                query::ONE_PR_QUEUE_QUERY,
                query::ONE_PR_QUERY,
                json!({"owner": r.owner, "name": r.name, "n": number}),
            )
            .await?;
        let repo_data = data.repository.ok_or(ObserveError::NotFound)?;
        let main = repo_data
            .default_branch_ref
            .as_ref()
            .and_then(|branch_ref| map::main_view(branch_ref, repo_data.rulesets.as_ref()));
        let default_branch = repo_data.default_branch_ref.map(|b| b.name);
        match repo_data.pull_request {
            None => Ok(None),
            Some(pr) => {
                let mut snap = self
                    .snapshot(&r, repo, pr, default_branch.as_deref(), known)
                    .await?;
                snap.main = main;
                snap.read_started_at = Some(started);
                snap.mark_full_read(started);
                Ok(Some(snap))
            }
        }
    }
    /// One REST page: `GET /pulls?state=all&sort=updated&direction=desc&per_page=50`.
    async fn recent_changes(
        &self,
        repo: &ForgeRepo,
    ) -> Result<Option<Vec<super::forge::RecentChange>>, ObserveError> {
        let r = Self::repo_ref(repo)?;
        let path = format!(
            "/repos/{}/{}/pulls?state=all&sort=updated&direction=desc&per_page={}",
            r.owner,
            r.name,
            super::forge::RECENT_CHANGES
        );
        let (pulls, _): (Vec<crate::delivery::github::api::PullRequest>, _) =
            self.transport.rest_get(&r, &path).await?;
        Ok(Some(
            pulls
                .into_iter()
                .map(|p| super::forge::RecentChange {
                    number: p.number,
                    open: p.state == "open" && p.merged_at.is_none(),
                    draft: p.draft,
                    author_bot: p
                        .user
                        .as_ref()
                        .is_some_and(|u| u.kind.as_deref() == Some("Bot")),
                    title: p.title,
                    source_branch: p.head.ref_,
                })
                .collect(),
        ))
    }

    async fn releases(
        &self,
        repo: &ForgeRepo,
        list: ReleaseList,
    ) -> Result<Option<Vec<ReleaseSeen>>, ObserveError> {
        self.read_releases(repo, list).await
    }

    async fn deployments(
        &self,
        repo: &ForgeRepo,
        environment: Option<&str>,
    ) -> Result<Option<Vec<DeploymentSeen>>, ObserveError> {
        self.read_deployments(repo, environment).await
    }

    async fn contains(
        &self,
        repo: &ForgeRepo,
        commit: &str,
        target: &str,
    ) -> Result<Option<bool>, ObserveError> {
        self.read_contains(repo, commit, target).await
    }

    async fn merged_from(
        &self,
        repo: &ForgeRepo,
        branch: &str,
        base: &str,
    ) -> Result<Option<Vec<super::model::LandedVia>>, ObserveError> {
        self.read_merged_from(repo, branch, base).await
    }

    async fn stacks(
        &self,
        repo: &ForgeRepo,
    ) -> Result<Option<super::forge::StackList>, ObserveError> {
        self.read_stacks(repo).await
    }
}

/// `github.com` for `https://api.github.com`; the host for a GHES base ending in `/api/v3`;
/// the URL's host (with its port) otherwise, so a loopback stub keeps its port.
pub fn github_host(api_url: &str) -> String {
    let base = api_url.trim_end_matches('/');
    let Ok(url) = reqwest::Url::parse(base) else {
        return base.to_string();
    };
    let host = url.host_str().unwrap_or_default();
    if host == "api.github.com" {
        return "github.com".to_string();
    }
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_group_checks_query_has_balanced_braces() {
        let q = MERGE_GROUP_CHECKS_QUERY;
        assert_eq!(q.matches('{').count(), q.matches('}').count(), "{q}");
    }

    #[test]
    fn merge_group_failure_reads_jobs_and_run_from_the_group_commit() {
        let data: MergeGroupCommit = serde_json::from_value(json!({
            "repository": {"object": {"statusCheckRollup": {"contexts": {"nodes": [
                {"__typename": "CheckRun", "name": "test (1/4)", "conclusion": "FAILURE",
                    "summary": "test sqlite_scope_lint::sqlite_sql_mentions_scope_id ... FAILED",
                    "checkSuite": {"workflowRun": {"url": "https://github.com/o/r/actions/runs/7"}}},
                {"__typename": "CheckRun", "name": "build", "conclusion": "SUCCESS"},
                {"__typename": "StatusContext", "context": "legacy", "state": "FAILURE"},
                {"__typename": "CheckRun", "name": "lint", "conclusion": "FAILURE"}
            ]}}}}
        }))
        .unwrap();
        assert_eq!(
            failing_merge_group_jobs(data),
            (
                vec!["test (1/4)".to_string(), "lint".to_string()],
                Some("test sqlite_scope_lint::sqlite_sql_mentions_scope_id ... FAILED".to_string()),
                Some("https://github.com/o/r/actions/runs/7".to_string()),
            )
        );
        let gone: MergeGroupCommit =
            serde_json::from_value(json!({"repository": {"object": null}})).unwrap();
        assert_eq!(failing_merge_group_jobs(gone), (vec![], None, None));
    }

    #[test]
    fn github_host_from_api_url() {
        assert_eq!(github_host("https://api.github.com"), "github.com");
        assert_eq!(github_host("https://api.github.com/"), "github.com");
        assert_eq!(github_host("https://ghe.acme.io/api/v3"), "ghe.acme.io");
        assert_eq!(github_host("http://127.0.0.1:9000"), "127.0.0.1:9000");
    }

    #[test]
    fn legacy_listed_files_are_not_carried_without_hunks() {
        let legacy = ListedFiles {
            files: Vec::new(),
            complete: true,
            hunks: None,
        };
        assert!(!known_files_have_hunks(Some(&legacy)));

        let backfilled = ListedFiles {
            hunks: Some(crate::delivery::hunks::HunkSet::default()),
            ..legacy.clone()
        };
        assert!(known_files_have_hunks(Some(&backfilled)));
        assert!(known_files_have_hunks(None));
    }

    #[test]
    fn merge_base_ranges_collapse_repeated_file_sections() {
        let patch = "diff --git a/src/a.rs b/src/a.rs\n@@ -4,2 +4,2 @@\n-old\n+new\ndiff --git a/src/b.rs b/src/b.rs\n@@ -9 +9 @@\n-old\n+new\ndiff --git a/src/a.rs b/src/a.rs\n@@ -4,2 +4,2 @@\n-old\n+new\n";
        let got = merge_base_hunks(patch).unwrap();
        assert_eq!(
            got,
            vec![
                crate::store::DeliveryMergeHunkRange {
                    path: "src/a.rs".into(),
                    start_line: 4,
                    end_line: 4,
                },
                crate::store::DeliveryMergeHunkRange {
                    path: "src/b.rs".into(),
                    start_line: 9,
                    end_line: 9,
                },
            ]
        );
    }
}
