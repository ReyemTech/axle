//! The parts of GitHub's REST responses the poller reads. Unknown fields are ignored; every
//! string here is third-party text, capped and rendered as text wherever it is shown.

use serde::Deserialize;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// `GET /repos/{o}/{r}/pulls` (list) and `/pulls/{n}` (one). The list leaves `mergeable`
/// and `mergeable_state` out; GitHub computes them only for a single PR.
#[derive(Debug, Clone, Deserialize)]
pub struct PullRequest {
    pub number: i64,
    /// `open` or `closed` (a merged PR is `closed` with `merged_at` set).
    pub state: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub html_url: String,
    pub merged_at: Option<String>,
    pub merge_commit_sha: Option<String>,
    pub head: Branch,
    pub base: Base,
    /// `None` while GitHub is still computing it (and always on the list).
    #[serde(default)]
    pub mergeable: Option<bool>,
    /// `clean`, `dirty`, `blocked`, `behind`, `unstable`, `draft`, `has_hooks` or `unknown`.
    #[serde(default)]
    pub mergeable_state: Option<String>,
    #[serde(default)]
    pub draft: bool,
    /// GraphQL node id used by `enqueuePullRequest`.
    #[serde(default)]
    pub node_id: Option<String>,
    /// Who opened the PR. An agent replying in its review threads with `gh` posts as this
    /// account, so replies by it are the owner's own (see `only_author_replies`).
    #[serde(default)]
    pub user: Option<User>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Branch {
    #[serde(rename = "ref")]
    pub ref_: String,
    pub sha: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Base {
    #[serde(rename = "ref")]
    pub ref_: String,
    pub repo: Option<BaseRepo>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BaseRepo {
    pub default_branch: String,
}

/// `GET /repos/{o}/{r}/commits/{sha}/check-runs`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CheckRuns {
    #[serde(default)]
    pub check_runs: Vec<CheckRun>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CheckRun {
    pub name: String,
    /// `queued`, `in_progress` or `completed`.
    pub status: String,
    pub conclusion: Option<String>,
}

/// `GET /repos/{o}/{r}/commits/{sha}/status`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CombinedStatus {
    /// `failure`, `pending` or `success` (`pending` also when there are no statuses).
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub statuses: Vec<Status>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Status {
    pub context: String,
    /// `error`, `failure`, `pending` or `success`.
    pub state: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct User {
    pub login: String,
}

/// `GET /repos/{o}/{r}/pulls/{n}/reviews` (oldest first).
#[derive(Debug, Clone, Deserialize)]
pub struct Review {
    pub id: i64,
    pub user: Option<User>,
    /// `APPROVED`, `CHANGES_REQUESTED`, `COMMENTED`, `DISMISSED` or `PENDING`.
    pub state: String,
    #[serde(default)]
    pub body: Option<String>,
    /// The commit the review was left on.
    #[serde(default)]
    pub commit_id: Option<String>,
    #[serde(default)]
    pub html_url: Option<String>,
}

/// One entry of `GET /repos/{o}/{r}/pulls/{n}/files` (a changed file; GitHub lists at most
/// 3000). A renamed file also names its old path.
#[derive(Debug, Clone, Deserialize)]
pub struct PrFile {
    pub filename: String,
    #[serde(default)]
    pub previous_filename: Option<String>,
    /// `added`, `removed`, `modified`, `renamed`, …
    #[serde(default)]
    pub status: Option<String>,
    /// The file's unified diff hunks; GitHub leaves it out for a binary or very large file.
    #[serde(default)]
    pub patch: Option<String>,
}

/// `GET /repos/{o}/{r}/pulls/{n}/comments` (review comments on the diff).
#[derive(Debug, Clone, Deserialize)]
pub struct ReviewComment {
    pub id: i64,
    pub user: Option<User>,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub line: Option<i64>,
    /// The line it was left on; `line` is null once GitHub no longer places it on the diff.
    #[serde(default)]
    pub original_line: Option<i64>,
    /// The comment it answers, for a reply in a thread.
    #[serde(default)]
    pub in_reply_to_id: Option<i64>,
    #[serde(default)]
    pub html_url: Option<String>,
}

/// `GET /repos/{o}/{r}/issues/{n}/comments` (the PR's conversation, oldest first).
#[derive(Debug, Clone, Deserialize)]
pub struct IssueComment {
    pub id: i64,
    pub user: Option<User>,
    #[serde(default)]
    pub body: String,
}

/// `GET /repos/{o}/{r}`: the merge methods the repository allows.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Repository {
    /// `None` when GitHub leaves the field out (it may for a token without admin or write
    /// access to the repository's settings).
    #[serde(default)]
    pub allow_merge_commit: Option<bool>,
    #[serde(default)]
    pub allow_squash_merge: Option<bool>,
    #[serde(default)]
    pub allow_rebase_merge: Option<bool>,
}

/// `PUT /repos/{o}/{r}/pulls/{n}/merge`, answered `200`.
#[derive(Debug, Clone, Deserialize)]
pub struct MergeResult {
    #[serde(default)]
    pub merged: bool,
    /// The merge commit.
    #[serde(default)]
    pub sha: Option<String>,
}

/// Response from `PUT /pulls/{n}/merge-async` and its UUID result endpoint.
#[derive(Debug, Clone, Deserialize)]
pub struct AsyncMergeResponse {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub details: AsyncMergeDetails,
    /// The accepted request UUID may be top-level in `202`/`409` responses.
    #[serde(default)]
    pub uuid: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AsyncMergeDetails {
    #[serde(default)]
    pub uuid: Option<String>,
    #[serde(default)]
    pub merge_method: Option<String>,
    #[serde(default)]
    pub expected_head_sha: Option<String>,
    #[serde(default)]
    pub sha: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub position: Option<i64>,
}
/// `GET /repos/{o}/{r}/compare/{base}...{head}` fields used to tell a descendant push from
/// a rewritten parent branch.
#[derive(Debug, Clone, Deserialize)]
pub struct CompareResult {
    pub status: String,
    #[serde(default)]
    pub ahead_by: u64,
    #[serde(default)]
    pub behind_by: u64,
}

/// The GraphQL read of one PR's review state, with `$queue` where the PR's
/// `isMergeQueueEnabled` goes (left out for GitHub Enterprise Server, which may not know it).
macro_rules! review_state_query {
    ($queue:literal) => {
        concat!(
            "query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    mergeCommitAllowed squashMergeAllowed rebaseMergeAllowed autoMergeAllowed
    viewerDefaultMergeMethod
    pullRequest(number: $number) {
      id state isDraft mergeable mergeStateStatus reviewDecision headRefOid baseRefOid title
      additions deletions ",
            $queue,
            "
      author { __typename login }
      autoMergeRequest { enabledAt }
      baseRef { branchProtectionRule {
        requiredStatusCheckContexts requiredStatusChecks { context }
      } }
      files(first: 100) { totalCount nodes { path } }
      commits(last: 20) {
        nodes { commit { author { user { login } } committer { user { login } } } }
      }
      headCommit: commits(last: 1) {
        nodes { commit { oid statusCheckRollup { contexts(first: 100) { nodes {
          __typename
          ... on CheckRun { name conclusion permalink checkSuite { app { slug } } }
          ... on StatusContext { context state targetUrl creator { login } }
        } } } } }
      }
      reviews(last: 100) {
        nodes {
          state authorAssociation author { __typename login } commit { oid } submittedAt url
          comments { totalCount }
        }
      }
      comments(last: 50) { nodes { author { __typename login } body createdAt url } }
      reviewThreads(first: 100) {
        totalCount pageInfo { hasNextPage endCursor }
        nodes { isResolved isOutdated comments(first: 1) { nodes { createdAt } } }
      }
    }
  }
}"
        )
    };
}

/// The GraphQL read of one PR's review state (`GithubClient::pr_review_state`): what
/// `delivery.auto_complete_on_clean_pr` and the auto-merge gate decide from, with the
/// repository's merge settings. GraphQL is needed because the REST API does not say whether a
/// review thread is resolved.
pub const REVIEW_STATE_QUERY: &str = review_state_query!("isMergeQueueEnabled");

/// `REVIEW_STATE_QUERY` for GitHub Enterprise Server: without `isMergeQueueEnabled`, which
/// older servers reject (the merge path asks `MERGE_QUEUE_QUERY` there instead).
pub const REVIEW_STATE_QUERY_GHES: &str = review_state_query!("");

/// A further page of one PR's review threads, after `REVIEW_STATE_QUERY`'s first 100.
pub const REVIEW_THREADS_QUERY: &str = "query($owner: String!, $name: String!, $number: Int!, \
                                        $after: String!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      reviewThreads(first: 100, after: $after) {
        totalCount pageInfo { hasNextPage endCursor }
        nodes { isResolved isOutdated comments(first: 1) { nodes { createdAt } } }
      }
    }
  }
}";

/// The current merge-queue entry for the task page (null when the PR is not in a queue).
pub const MERGE_QUEUE_ENTRY_QUERY: &str = "query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) { mergeQueueEntry { state } }
  }
}";

/// Whether a base branch requires merging through a queue (GHES fallback path).
pub const MERGE_QUEUE_QUERY: &str = "query($owner: String!, $name: String!, $branch: String!) {
  repository(owner: $owner, name: $name) { mergeQueue(branch: $branch) { id } }
}";

/// Add a PR to the queue only while its head still matches the SHA Axle checked.
/// Brings a PR up to date with its base (`$method`: `REBASE` or `MERGE`), only while its
/// head is still `$head`.
pub const UPDATE_PULL_REQUEST_BRANCH: &str = "mutation($id: ID!, $head: GitObjectID!, \
$method: PullRequestBranchUpdateMethod!) {
  updatePullRequestBranch(input: { pullRequestId: $id, expectedHeadOid: $head, \
updateMethod: $method }) {
    pullRequest { headRefOid }
  }
}";

/// Turns on GitHub's own auto-merge for a PR (`$method`: `MERGE`, `SQUASH` or `REBASE`),
/// only while its head is still `$head`.
pub const ENABLE_PULL_REQUEST_AUTO_MERGE: &str = "mutation($id: ID!, $head: GitObjectID!, \
$method: PullRequestMergeMethod!) {
  enablePullRequestAutoMerge(input: { pullRequestId: $id, expectedHeadOid: $head, \
mergeMethod: $method }) {
    pullRequest { autoMergeRequest { enabledAt } }
  }
}";

/// Turns GitHub's auto-merge off for a PR.
pub const DISABLE_PULL_REQUEST_AUTO_MERGE: &str = "mutation($id: ID!) {
  disablePullRequestAutoMerge(input: { pullRequestId: $id }) { pullRequest { id } }
}";

/// One PR's node id and head, for the mutations outside the poller (the pause button).
pub const PR_NODE_QUERY: &str = "query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) { pullRequest(number: $number) { id headRefOid } }
}";

/// The commit status context Axle's gate posts (`delivery.native_auto_merge`): GitHub's
/// auto-merge may only merge a head that carries it as a success, once the base branch
/// requires it.
pub const GATE_CONTEXT: &str = "axle/gate";

/// The answer to a mutation: only whether GitHub said no, and why.
#[derive(Debug, Clone, Deserialize)]
pub struct GqlMutationResponse {
    #[serde(default)]
    pub data: Option<serde_json::Value>,
    #[serde(default)]
    pub errors: Vec<GqlError>,
}

pub const ENQUEUE_PULL_REQUEST: &str = "mutation($id: ID!, $head: GitObjectID!) {
  enqueuePullRequest(input: { pullRequestId: $id, expectedHeadOid: $head }) {
    mergeQueueEntry { id position state }
  }
}";

#[derive(Debug, Clone, Deserialize)]
pub struct GqlMergeQueueResponse {
    pub data: Option<GqlMergeQueueData>,
    #[serde(default)]
    pub errors: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GqlMergeQueueData {
    pub repository: Option<GqlMergeQueueRepository>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GqlMergeQueueRepository {
    pub merge_queue: Option<GqlMergeQueueId>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GqlMergeQueueId {
    pub id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GqlEnqueueResponse {
    pub data: Option<GqlEnqueueData>,
    #[serde(default)]
    pub errors: Vec<GqlError>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GqlEnqueueData {
    pub enqueue_pull_request: Option<GqlEnqueuePayload>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GqlEnqueuePayload {
    pub merge_queue_entry: Option<MergeQueueEntry>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MergeQueueEntry {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub position: Option<i64>,
    #[serde(default)]
    pub state: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GqlError {
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub message: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GqlMergeQueueEntryResponse {
    pub data: Option<GqlMergeQueueEntryData>,
    #[serde(default)]
    pub errors: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GqlMergeQueueEntryData {
    pub repository: Option<GqlMergeQueueEntryRepository>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GqlMergeQueueEntryRepository {
    pub pull_request: Option<GqlMergeQueuePullRequest>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GqlMergeQueuePullRequest {
    pub merge_queue_entry: Option<GqlMergeQueueEntry>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GqlMergeQueueEntry {
    pub state: String,
}

/// GraphQL's answer to `REVIEW_THREADS_QUERY`.
#[derive(Debug, Clone, Deserialize)]
pub struct GqlThreadsResponse {
    pub data: Option<GqlThreadsData>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GqlThreadsData {
    pub repository: Option<GqlThreadsRepository>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GqlThreadsRepository {
    pub pull_request: Option<GqlThreadsPull>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GqlThreadsPull {
    pub review_threads: GqlThreads,
}

/// GraphQL's answer to `REVIEW_STATE_QUERY`.
#[derive(Debug, Clone, Deserialize)]
pub struct GqlResponse {
    pub data: Option<GqlData>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GqlData {
    pub repository: Option<GqlRepository>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GqlRepository {
    pub pull_request: Option<GqlPull>,
    #[serde(flatten)]
    pub merge: RepoMergeSettings,
}

/// The repository's merge settings as GraphQL reports them (`None`: not said, for a token
/// that may not read them, or an older server).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoMergeSettings {
    #[serde(default)]
    pub merge_commit_allowed: Option<bool>,
    #[serde(default)]
    pub squash_merge_allowed: Option<bool>,
    #[serde(default)]
    pub rebase_merge_allowed: Option<bool>,
    #[serde(default)]
    pub auto_merge_allowed: Option<bool>,
    /// `MERGE`, `SQUASH` or `REBASE`: the method the reader's merge button offers first.
    #[serde(default)]
    pub viewer_default_merge_method: Option<String>,
}

/// One PR's review state as GraphQL reports it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GqlPull {
    /// `OPEN`, `CLOSED` or `MERGED`.
    pub state: String,
    #[serde(default)]
    pub is_draft: bool,
    /// `MERGEABLE`, `CONFLICTING` or `UNKNOWN` (still being computed).
    #[serde(default)]
    pub mergeable: Option<String>,
    pub head_ref_oid: String,
    /// The PR's node id, for the mutations (`updatePullRequestBranch`,
    /// `enablePullRequestAutoMerge`).
    #[serde(default)]
    pub id: Option<String>,
    pub author: Option<GqlActor>,
    pub reviews: GqlNodes<GqlReview>,
    pub comments: GqlNodes<GqlComment>,
    pub review_threads: GqlThreads,
    /// `CLEAN`, `BLOCKED`, `BEHIND`, `UNSTABLE`, `DIRTY`, `HAS_HOOKS`, `DRAFT` or `UNKNOWN`:
    /// whether GitHub's own rules let the PR merge now.
    #[serde(default)]
    pub merge_state_status: Option<String>,
    /// `APPROVED`, `CHANGES_REQUESTED` or `REVIEW_REQUIRED` (`None`: no review is required).
    #[serde(default)]
    pub review_decision: Option<String>,
    #[serde(default)]
    pub base_ref_oid: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub additions: Option<i64>,
    #[serde(default)]
    pub deletions: Option<i64>,
    /// Whether the base branch merges through a queue (`None`: not asked, on GHES).
    #[serde(default)]
    pub is_merge_queue_enabled: Option<bool>,
    /// The first 100 changed paths (`None` when GitHub left them out).
    #[serde(default)]
    pub files: Option<GqlFiles>,
    /// The last 20 commits, with the GitHub users who wrote and committed them.
    #[serde(default)]
    pub commits: Option<GqlNodes<GqlPrCommit>>,
    /// GitHub's auto-merge on the PR (`None`: off).
    #[serde(default)]
    pub auto_merge_request: Option<serde_json::Value>,
    /// The base branch's classic protection rule, when the token may read it.
    #[serde(default)]
    pub base_ref: Option<GqlBaseRef>,
    /// The last commit with its checks and statuses (`review.check_apps`).
    #[serde(default)]
    pub head_commit: Option<GqlNodes<GqlHeadCommit>>,
    /// The repository's merge settings, copied in from the enclosing `repository` by
    /// `GithubClient::pr_review_state`.
    #[serde(skip)]
    pub repo: RepoMergeSettings,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GqlFiles {
    pub total_count: i64,
    #[serde(default = "Vec::new")]
    pub nodes: Vec<GqlFile>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GqlFile {
    pub path: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GqlBaseRef {
    #[serde(default)]
    pub branch_protection_rule: Option<GqlProtection>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GqlProtection {
    #[serde(default)]
    pub required_status_check_contexts: Option<Vec<String>>,
    #[serde(default)]
    pub required_status_checks: Option<Vec<GqlRequiredCheck>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GqlRequiredCheck {
    #[serde(default)]
    pub context: String,
}

impl GqlProtection {
    /// Whether the rule requires the `axle/gate` status check.
    pub fn requires_gate(&self) -> bool {
        self.required_status_check_contexts
            .iter()
            .flatten()
            .any(|c| c == GATE_CONTEXT)
            || self
                .required_status_checks
                .iter()
                .flatten()
                .any(|c| c.context == GATE_CONTEXT)
    }
}

/// `GET /repos/{o}/{r}/branches/{b}/protection/required_status_checks` (classic protection).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RequiredStatusChecks {
    #[serde(default)]
    pub contexts: Vec<String>,
    #[serde(default)]
    pub checks: Vec<GqlRequiredCheck>,
}

/// One rule of `GET /repos/{o}/{r}/rules/branches/{branch}` (rulesets).
#[derive(Debug, Clone, Deserialize)]
pub struct BranchRule {
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub parameters: Option<serde_json::Value>,
}

/// The PR's last commit, with its check runs and commit statuses.
#[derive(Debug, Clone, Deserialize)]
pub struct GqlHeadCommit {
    pub commit: GqlCheckedCommit,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GqlCheckedCommit {
    pub oid: String,
    #[serde(default)]
    pub status_check_rollup: Option<GqlRollup>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GqlRollup {
    pub contexts: GqlNodes<GqlCheckContext>,
}

/// A check run or a commit status on a commit (`__typename` `CheckRun` or `StatusContext`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GqlCheckContext {
    #[serde(rename = "__typename", default)]
    pub typename: Option<String>,
    /// A check run's `SUCCESS`, `FAILURE`, `NEUTRAL`, … (`None` while it runs).
    #[serde(default)]
    pub conclusion: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub permalink: Option<String>,
    #[serde(default)]
    pub check_suite: Option<GqlCheckSuite>,
    /// A commit status's `SUCCESS`, `FAILURE`, `PENDING`, `ERROR` or `EXPECTED`.
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub context: Option<String>,
    #[serde(default)]
    pub target_url: Option<String>,
    #[serde(default)]
    pub creator: Option<User>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GqlCheckSuite {
    #[serde(default)]
    pub app: Option<GqlApp>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GqlApp {
    pub slug: String,
}

/// One of the PR's commits.
#[derive(Debug, Clone, Deserialize)]
pub struct GqlPrCommit {
    pub commit: GqlCommitPeople,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GqlCommitPeople {
    #[serde(default)]
    pub author: Option<GqlGitActor>,
    #[serde(default)]
    pub committer: Option<GqlGitActor>,
}

/// A git author or committer, with the GitHub user it maps to (`None`: no account).
#[derive(Debug, Clone, Deserialize)]
pub struct GqlGitActor {
    #[serde(default)]
    pub user: Option<User>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GqlNodes<T> {
    #[serde(default = "Vec::new")]
    pub nodes: Vec<T>,
}

/// A login, and whether it is a `Bot` (a GitHub App), a `User`, …
#[derive(Debug, Clone, Deserialize)]
pub struct GqlActor {
    #[serde(rename = "__typename", default)]
    pub typename: Option<String>,
    pub login: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GqlReview {
    /// `APPROVED`, `CHANGES_REQUESTED`, `COMMENTED`, `DISMISSED` or `PENDING`.
    pub state: String,
    pub author: Option<GqlActor>,
    /// `OWNER`, `MEMBER`, `COLLABORATOR`, `CONTRIBUTOR`, `NONE`, … (`None`: not said).
    #[serde(default, rename = "authorAssociation")]
    pub author_association: Option<String>,
    /// The commit the review was left on.
    pub commit: Option<GqlCommit>,
    #[serde(default, rename = "submittedAt")]
    pub submitted_at: Option<String>,
    /// How many review comments it holds (`None` when GitHub left it out).
    #[serde(default)]
    pub comments: Option<GqlCount>,
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GqlCount {
    pub total_count: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GqlCommit {
    pub oid: String,
}

/// A comment in the PR's conversation.
#[derive(Debug, Clone, Deserialize)]
pub struct GqlComment {
    pub author: Option<GqlActor>,
    #[serde(default)]
    pub body: String,
    #[serde(default, rename = "createdAt")]
    pub created_at: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GqlThreads {
    pub total_count: i64,
    pub page_info: GqlPageInfo,
    #[serde(default = "Vec::new")]
    pub nodes: Vec<GqlThread>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GqlPageInfo {
    pub has_next_page: bool,
    /// Where the next page starts.
    #[serde(default)]
    pub end_cursor: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GqlThread {
    pub is_resolved: bool,
    pub is_outdated: bool,
    /// The thread's first comment (when it was opened).
    pub comments: GqlNodes<GqlThreadComment>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GqlThreadComment {
    pub created_at: Option<String>,
}

/// `GET /repos/{o}/{r}/releases`.
#[derive(Debug, Clone, Deserialize)]
pub struct Release {
    pub id: i64,
    pub tag_name: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub html_url: String,
    /// `None` for a draft.
    #[serde(default)]
    pub published_at: Option<String>,
}

impl Release {
    pub fn published(&self) -> Option<OffsetDateTime> {
        parse_time(self.published_at.as_deref())
    }
}

/// `GET /repos/{o}/{r}/tags`.
#[derive(Debug, Clone, Deserialize)]
pub struct Tag {
    pub name: String,
    pub commit: TagCommit,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TagCommit {
    pub sha: String,
}

/// `GET /repos/{o}/{r}/commits/{ref}`: the commit a tag or SHA names, and when it was
/// committed.
#[derive(Debug, Clone, Deserialize)]
pub struct Commit {
    pub sha: String,
    #[serde(default)]
    pub commit: Option<CommitDetail>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CommitDetail {
    #[serde(default)]
    pub committer: Option<CommitPerson>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CommitPerson {
    #[serde(default)]
    pub date: Option<String>,
}

impl Commit {
    /// The committer date.
    pub fn date(&self) -> Option<OffsetDateTime> {
        parse_time(
            self.commit
                .as_ref()
                .and_then(|c| c.committer.as_ref())
                .and_then(|p| p.date.as_deref()),
        )
    }
}

/// `GET /repos/{o}/{r}/compare/{base}...{head}`: `head` contains `base` when `status` is
/// `ahead` or `identical`. `commits` lists at most 250 of `total_commits`.
#[derive(Debug, Clone, Deserialize)]
pub struct Compare {
    pub status: String,
    #[serde(default)]
    pub total_commits: u32,
    #[serde(default)]
    pub commits: Vec<CompareCommit>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CompareCommit {
    pub sha: String,
}

/// `GET /repos/{o}/{r}/deployments`.
#[derive(Debug, Clone, Deserialize)]
pub struct Deployment {
    pub id: i64,
    pub sha: String,
    #[serde(rename = "ref", default)]
    pub ref_: String,
    #[serde(default)]
    pub environment: String,
    #[serde(default)]
    pub created_at: Option<String>,
}

impl Deployment {
    pub fn created(&self) -> Option<OffsetDateTime> {
        parse_time(self.created_at.as_deref())
    }
}

/// `GET /repos/{o}/{r}/deployments/{id}/statuses`, newest first.
#[derive(Debug, Clone, Deserialize)]
pub struct DeploymentStatus {
    /// `error`, `failure`, `inactive`, `in_progress`, `queued`, `pending` or `success`.
    pub state: String,
    #[serde(default)]
    pub environment_url: Option<String>,
    #[serde(default)]
    pub log_url: Option<String>,
    #[serde(default)]
    pub target_url: Option<String>,
}

impl DeploymentStatus {
    /// Where the deploy can be seen: the environment's URL, else the log, else the target.
    pub fn url(&self) -> Option<&str> {
        [&self.environment_url, &self.log_url, &self.target_url]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .find(|u| !u.is_empty())
    }
}

/// A GitHub timestamp (RFC 3339), `None` when absent or unreadable.
pub fn parse_time(s: Option<&str>) -> Option<OffsetDateTime> {
    s.and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pull_request_decodes() {
        let pr: PullRequest = serde_json::from_value(serde_json::json!({
            "number": 12, "state": "closed", "title": "Rate limit",
            "html_url": "https://github.com/acme/web/pull/12",
            "merged_at": "2026-11-28T10:00:00Z", "merge_commit_sha": "abc123",
            "head": { "ref": "feat/axl-4deae8e3", "sha": "h1" },
            "base": { "ref": "main", "repo": { "default_branch": "main" } },
            "mergeable": true, "mergeable_state": "clean", "extra": 1
        }))
        .unwrap();
        assert_eq!(pr.head.ref_, "feat/axl-4deae8e3");
        assert_eq!(pr.base.repo.unwrap().default_branch, "main");
        assert!(parse_time(pr.merged_at.as_deref()).is_some());
        assert_eq!(pr.mergeable, Some(true));
    }
}
