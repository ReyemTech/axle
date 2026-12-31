//! The batched GraphQL reads and the serde mirror of their one shared fragment.

use serde::Deserialize;

/// Pull requests per GraphQL page.
pub(crate) const PR_PAGE: u32 = 20;
/// Pages read per repository and reconcile: 100 open PRs. A larger repository is read in
/// turns, each reconcile going on from where the last one stopped.
pub(crate) const MAX_PAGES: u32 = 5;

/// Pages of review threads (50 each) read per PR, the fragment's first page included: 500
/// threads. A PR with more keeps its threads marked incomplete.
pub(crate) const MAX_THREAD_PAGES: u32 = 10;

/// The inside of a `reviewThreads` connection: its count, its cursor and each thread's
/// fields. Shared by the `Cr` fragment's first page and `THREADS_QUERY`'s later ones.
macro_rules! thread_page {
    () => {
        concat!(
    "totalCount pageInfo { hasNextPage endCursor } nodes { isResolved isOutdated path line diffSide ",
    "comments(first: 1) { nodes { id databaseId author { __typename login } body createdAt url } } ",
    "repliers: comments(first: 20) { nodes { author { login } } } ",
    "latest: comments(last: 20) { nodes { id databaseId author { __typename login } body createdAt url } } } "
        )
    };
}

/// The `Cr` fragment, shared by both queries. Required checks come from the base branch's
/// protection rule (`baseRef`), not from `isRequired`, whose argument cannot name a node's
/// own id in a batched query.
macro_rules! fragment {
    () => {
        concat!(
    "fragment Cr on PullRequest { id number title body state isDraft url createdAt updatedAt ",
    "author { __typename login } headRefName headRefOid isCrossRepository baseRefName baseRefOid ",
    "baseRef { branchProtectionRule { requiredStatusCheckContexts requiredStatusChecks { context } } } ",
    "mergeable mergeStateStatus mergedAt mergeCommit { oid parents { totalCount } } ",
    "commits(last: 30) { totalCount nodes { commit { oid messageHeadline authors(first: 3) { nodes { user { login } email } } } } } ",
    "latestHeadCheck: commits(last: 1) { nodes { commit { statusCheckRollup { state ",
    "contexts(first: 100) { pageInfo { hasNextPage } nodes { __typename ",
    "... on CheckRun { name status conclusion detailsUrl checkSuite { app { slug } } } ",
    "... on StatusContext { context state targetUrl } } } } } } } ",
    "reviews(last: 100) { totalCount nodes { id author { __typename login } authorAssociation state submittedAt commit { oid } comments { totalCount } } } ",
    "reviewThreads(first: 50) { ", thread_page!(), "} ",
    "comments(last: 50) { totalCount nodes { id author { __typename login } body createdAt url } } ",
    "readyEvents: timelineItems(last: 1, itemTypes: [READY_FOR_REVIEW_EVENT]) { nodes { ... on ReadyForReviewEvent { createdAt } } } ",
    "files(first: 100) { totalCount nodes { path additions deletions changeType } } }"
        )
    };
}

/// The default branch's head commit and branch protection rule, read with every PR query
/// so a snapshot's `main` is as old as its PR. Rulesets live on Repository and are selected
/// alongside this ref by `repository_rulesets!` below.
macro_rules! main_ref {
    () => {
        concat!(
            "target { ... on Commit { oid statusCheckRollup { state ",
            "contexts(first: 100) { pageInfo { hasNextPage } nodes { __typename ",
            "... on CheckRun { name status conclusion detailsUrl checkSuite { app { slug } } } ",
            "... on StatusContext { context state targetUrl } } } } } } ",
            "branchProtectionRule { requiredStatusCheckContexts requiredStatusChecks { context } } "
        )
    };
}

/// Active branch rulesets are a Repository field, not a Ref field.
macro_rules! repository_rulesets {
    () => {
        concat!(
            "rulesets(first: 100, includeParents: true, targets: [BRANCH]) { totalCount pageInfo { hasNextPage } ",
            "nodes { enforcement conditions { refName { include exclude } } ",
            "rules(first: 100, type: REQUIRED_STATUS_CHECKS) { totalCount pageInfo { hasNextPage } ",
            "nodes { parameters { ... on RequiredStatusChecksParameters { requiredStatusChecks { context } } } } } } } "
        )
    };
}

/// Open pull requests of one repository, newest first. The order is by creation, which a
/// PR's activity does not change, so a cursor kept between reconciles (see
/// `GithubForge::observe_repo`) still marks the same place in the list.
pub const OPEN_PRS_QUERY: &str = concat!(
    "query($owner: String!, $name: String!, $first: Int!, $after: String) { ",
    "rateLimit { cost remaining resetAt } ",
    "repository(owner: $owner, name: $name) { defaultBranchRef { name ",
    main_ref!(),
    "} ",
    repository_rulesets!(),
    "pullRequests(states: OPEN, first: $first, after: $after, ",
    "orderBy: {field: CREATED_AT, direction: DESC}) { ",
    "pageInfo { hasNextPage endCursor } nodes { ...Cr } } } } ",
    fragment!()
);

/// One pull request in any state.
pub const ONE_PR_QUERY: &str = concat!(
    "query($owner: String!, $name: String!, $n: Int!) { ",
    "rateLimit { cost remaining resetAt } ",
    "repository(owner: $owner, name: $name) { defaultBranchRef { name ",
    main_ref!(),
    "} ",
    repository_rulesets!(),
    "pullRequest(number: $n) { ...Cr } } } ",
    fragment!()
);

/// The `Mq` fragment: the PR's merge-queue entry, its latest merge-queue event, and whether a
/// push came after it (`lastPush`: the latest removal, force push or commit). Kept out
/// of `Cr` so a credential that cannot read merge queues still reads everything else: the
/// observer sends the `*_QUEUE_QUERY` variants and falls back to the plain ones when GitHub
/// refuses these fields (`GithubForge::queue_refused`).
macro_rules! queue_fragment {
    () => {
        concat!(
    "fragment Mq on PullRequest { mergeQueueEntry { state position enqueuedAt } ",
    "queueEvents: timelineItems(last: 1, itemTypes: [ADDED_TO_MERGE_QUEUE_EVENT, REMOVED_FROM_MERGE_QUEUE_EVENT]) { ",
    "nodes { __typename ... on RemovedFromMergeQueueEvent { id createdAt reason beforeCommit { oid } } ",
    "... on AddedToMergeQueueEvent { id createdAt } } } ",
    "lastPush: timelineItems(last: 1, itemTypes: [REMOVED_FROM_MERGE_QUEUE_EVENT, HEAD_REF_FORCE_PUSHED_EVENT, PULL_REQUEST_COMMIT]) { ",
    "nodes { __typename ... on RemovedFromMergeQueueEvent { id } } } }"
        )
    };
}

/// `OPEN_PRS_QUERY` with the merge-queue fields (`Mq`).
pub const OPEN_PRS_QUEUE_QUERY: &str = concat!(
    "query($owner: String!, $name: String!, $first: Int!, $after: String) { ",
    "rateLimit { cost remaining resetAt } ",
    "repository(owner: $owner, name: $name) { defaultBranchRef { name ",
    main_ref!(),
    "} ",
    repository_rulesets!(),
    "pullRequests(states: OPEN, first: $first, after: $after, ",
    "orderBy: {field: CREATED_AT, direction: DESC}) { ",
    "pageInfo { hasNextPage endCursor } nodes { ...Cr ...Mq } } } } ",
    fragment!(),
    " ",
    queue_fragment!()
);

/// `ONE_PR_QUERY` with the merge-queue fields (`Mq`).
pub const ONE_PR_QUEUE_QUERY: &str = concat!(
    "query($owner: String!, $name: String!, $n: Int!) { ",
    "rateLimit { cost remaining resetAt } ",
    "repository(owner: $owner, name: $name) { defaultBranchRef { name ",
    main_ref!(),
    "} ",
    repository_rulesets!(),
    "pullRequest(number: $n) { ...Cr ...Mq } } } ",
    fragment!(),
    " ",
    queue_fragment!()
);

/// Words in a GraphQL error that name the `Mq` fragment's fields: GitHub refusing them (a
/// credential without merge-queue access, or a server without merge queues).
pub(crate) const QUEUE_FIELD_WORDS: &[&str] = &[
    "mergeQueueEntry",
    "queueEvents",
    "MergeQueue",
    "MERGE_QUEUE",
];

/// The review threads of one pull request after `$after`: the pages past the fragment's
/// first, read by `GithubForge::read_threads` while `hasNextPage` holds.
pub const THREADS_QUERY: &str = concat!(
    "query($owner: String!, $name: String!, $n: Int!, $after: String) { ",
    "rateLimit { cost remaining resetAt } ",
    "repository(owner: $owner, name: $name) { pullRequest(number: $n) { ",
    "reviewThreads(first: 50, after: $after) { ",
    thread_page!(),
    "} } } }"
);

#[derive(Debug, Deserialize)]
pub(crate) struct ThreadsData {
    pub repository: Option<ThreadsRepo>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThreadsRepo {
    pub pull_request: Option<ThreadsPr>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThreadsPr {
    #[serde(default)]
    pub review_threads: Conn<GqlThread>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct OpenData {
    pub repository: Option<OpenRepo>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OpenRepo {
    pub default_branch_ref: Option<Named>,
    #[serde(default)]
    pub rulesets: Option<Conn<GqlRuleset>>,
    pub pull_requests: PrPage,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PrPage {
    pub page_info: PageInfo,
    pub nodes: Vec<Option<GqlPr>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PageInfo {
    #[serde(default)]
    pub has_next_page: bool,
    #[serde(default)]
    pub end_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct OneData {
    pub repository: Option<OneRepo>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OneRepo {
    pub default_branch_ref: Option<Named>,
    #[serde(default)]
    pub rulesets: Option<Conn<GqlRuleset>>,
    pub pull_request: Option<GqlPr>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Named {
    pub name: String,
    /// The default branch's head commit (`main_ref!`); absent on other refs.
    #[serde(default)]
    pub target: Option<GqlMainCommit>,
    #[serde(default, rename = "branchProtectionRule")]
    pub branch_protection_rule: Option<GqlProtection>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GqlRuleset {
    pub enforcement: String,
    pub conditions: GqlRulesetConditions,
    #[serde(default)]
    pub rules: Option<Conn<GqlRule>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GqlRulesetConditions {
    pub ref_name: Option<GqlRefNameCondition>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GqlRefNameCondition {
    #[serde(default)]
    pub include: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GqlRule {
    pub parameters: Option<GqlRuleParameters>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GqlRuleParameters {
    #[serde(default)]
    pub required_status_checks: Vec<GqlRequiredCheck>,
}

/// The default branch's head commit with its checks.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GqlMainCommit {
    #[serde(default)]
    pub oid: String,
    pub status_check_rollup: Option<GqlRollup>,
}

/// A GraphQL connection: GitHub's own count and the nodes it returned (a node can be null).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Conn<T> {
    #[serde(default)]
    pub total_count: i64,
    #[serde(default = "Vec::new")]
    pub nodes: Vec<Option<T>>,
    /// Asked for only where a connection is paged (`reviewThreads`); absent elsewhere.
    #[serde(default)]
    pub page_info: PageInfo,
}

impl<T> Default for Conn<T> {
    fn default() -> Self {
        Self {
            total_count: 0,
            nodes: Vec::new(),
            page_info: PageInfo::default(),
        }
    }
}

impl<T> Conn<T> {
    pub fn items(&self) -> impl Iterator<Item = &T> {
        self.nodes.iter().flatten()
    }

    /// GitHub returned every item it counts. A null node (a deleted review, a ghost) still
    /// fills its slot in the page and in `totalCount`, so it counts here.
    pub fn is_complete(&self) -> bool {
        self.total_count <= self.nodes.len() as i64
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct GqlActor {
    #[serde(rename = "__typename", default)]
    pub typename: String,
    #[serde(default)]
    pub login: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GqlPr {
    pub number: i64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    pub state: String,
    #[serde(default)]
    pub is_draft: bool,
    #[serde(default)]
    pub created_at: Option<String>,
    /// When GitHub last changed the PR: the order a webhook patch is checked against.
    #[serde(default)]
    pub updated_at: Option<String>,
    /// The last `ReadyForReviewEvent`: when the PR was last marked ready for review.
    #[serde(default)]
    pub ready_events: Conn<GqlCreated>,
    pub author: Option<GqlActor>,
    #[serde(default)]
    pub head_ref_name: String,
    #[serde(default)]
    pub head_ref_oid: String,
    /// Whether the head branch is in another repository (a fork).
    #[serde(default)]
    pub is_cross_repository: Option<bool>,
    #[serde(default)]
    pub base_ref_name: String,
    #[serde(default)]
    pub base_ref_oid: String,
    pub base_ref: Option<GqlBaseRef>,
    pub mergeable: Option<String>,
    pub merge_state_status: Option<String>,
    pub merged_at: Option<String>,
    pub merge_commit: Option<GqlMergeCommit>,
    #[serde(default)]
    pub commits: Conn<GqlCommitNode>,
    #[serde(default)]
    pub latest_head_check: Conn<GqlHeadCheck>,
    /// The last 100 reviews, oldest first: every round, not only each reviewer's latest.
    #[serde(default)]
    pub reviews: Conn<GqlReview>,
    #[serde(default)]
    pub review_threads: Conn<GqlThread>,
    #[serde(default)]
    pub comments: Conn<GqlComment>,
    #[serde(default)]
    pub files: Conn<GqlFile>,
    /// The `Mq` fragment's fields: absent when the plain query was sent.
    #[serde(default)]
    pub merge_queue_entry: Option<GqlQueueEntry>,
    #[serde(default)]
    pub queue_events: Option<Conn<GqlQueueEvent>>,
    /// The latest removal, force push or commit: a removal that is not this one was
    /// followed by a push.
    #[serde(default)]
    pub last_push: Option<Conn<GqlQueueEvent>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GqlQueueEntry {
    pub state: Option<String>,
    #[serde(default)]
    pub position: i64,
    pub enqueued_at: Option<String>,
}

/// A timeline event read only for its time.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GqlCreated {
    pub created_at: Option<String>,
}

/// An `AddedToMergeQueueEvent` or a `RemovedFromMergeQueueEvent`: one flat shape.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GqlQueueEvent {
    #[serde(rename = "__typename", default)]
    pub typename: String,
    #[serde(default)]
    pub id: String,
    pub created_at: Option<String>,
    pub reason: Option<String>,
    pub before_commit: Option<GqlOid>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GqlBaseRef {
    pub branch_protection_rule: Option<GqlProtection>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GqlProtection {
    #[serde(default)]
    pub required_status_check_contexts: Vec<String>,
    #[serde(default)]
    pub required_status_checks: Vec<GqlRequiredCheck>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GqlRequiredCheck {
    #[serde(default)]
    pub context: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GqlMergeCommit {
    #[serde(default)]
    pub oid: String,
    pub parents: Option<Count>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Count {
    #[serde(default)]
    pub total_count: i64,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GqlCommitNode {
    pub commit: GqlCommit,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GqlCommit {
    #[serde(default)]
    pub oid: String,
    #[serde(default)]
    pub message_headline: String,
    #[serde(default)]
    pub authors: Conn<GqlCommitAuthor>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GqlCommitAuthor {
    pub user: Option<GqlLogin>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GqlLogin {
    #[serde(default)]
    pub login: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GqlHeadCheck {
    pub commit: GqlHeadCommit,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GqlHeadCommit {
    pub status_check_rollup: Option<GqlRollup>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GqlRollup {
    pub state: Option<String>,
    #[serde(default)]
    pub contexts: GqlContexts,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GqlContexts {
    #[serde(default)]
    pub page_info: PageInfo,
    #[serde(default)]
    pub nodes: Vec<Option<GqlContext>>,
}

/// A check run or a status context: one flat shape, the unused half absent.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GqlContext {
    #[serde(rename = "__typename", default)]
    pub typename: String,
    pub name: Option<String>,
    pub status: Option<String>,
    pub conclusion: Option<String>,
    pub details_url: Option<String>,
    pub check_suite: Option<GqlSuite>,
    pub context: Option<String>,
    pub state: Option<String>,
    pub target_url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GqlSuite {
    pub app: Option<GqlApp>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GqlApp {
    pub slug: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GqlReview {
    /// The review's node id.
    #[serde(default)]
    pub id: Option<String>,
    pub author: Option<GqlActor>,
    pub author_association: Option<String>,
    pub state: String,
    pub submitted_at: Option<String>,
    pub commit: Option<GqlOid>,
    #[serde(default)]
    pub comments: Option<GqlTotal>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GqlTotal {
    #[serde(default)]
    pub total_count: i64,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GqlOid {
    #[serde(default)]
    pub oid: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GqlThread {
    #[serde(default)]
    pub is_resolved: bool,
    #[serde(default)]
    pub is_outdated: bool,
    pub path: Option<String>,
    pub line: Option<i64>,
    /// `LEFT` or `RIGHT`.
    #[serde(default)]
    pub diff_side: Option<String>,
    #[serde(default)]
    pub comments: Conn<GqlComment>,
    #[serde(default)]
    pub repliers: Conn<GqlReplier>,
    #[serde(default)]
    pub latest: Conn<GqlComment>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GqlReplier {
    pub author: Option<GqlLogin>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GqlComment {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub database_id: Option<i64>,
    pub author: Option<GqlActor>,
    #[serde(default)]
    pub body: String,
    pub created_at: Option<String>,
    pub url: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GqlFile {
    pub path: String,
    #[serde(default)]
    pub additions: i64,
    #[serde(default)]
    pub deletions: i64,
    pub change_type: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_have_no_is_required_and_no_bare_field_arguments() {
        for q in [OPEN_PRS_QUERY, ONE_PR_QUERY] {
            assert!(!q.contains("isRequired"));
            assert!(!q.contains(": id)") && !q.contains(": id,"));
            assert!(q.contains("rateLimit { cost remaining resetAt }"));
            assert!(q.contains("branchProtectionRule"));
            assert!(q.contains("authors(first: 3) { nodes { user { login } email } }"));
            assert!(q.contains(
                "reviewThreads(first: 50) { totalCount pageInfo { hasNextPage endCursor } nodes {"
            ));
        }
        assert!(
            THREADS_QUERY.contains("reviewThreads(first: 50, after: $after) { totalCount pageInfo")
        );
        assert!(THREADS_QUERY.contains("rateLimit { cost remaining resetAt }"));
    }

    #[test]
    fn queries_read_the_default_branch_head_and_its_checks() {
        for q in [
            OPEN_PRS_QUERY,
            ONE_PR_QUERY,
            OPEN_PRS_QUEUE_QUERY,
            ONE_PR_QUEUE_QUERY,
        ] {
            assert!(q.contains(
                "defaultBranchRef { name target { ... on Commit { oid statusCheckRollup { state "
            ));
            assert!(q.contains(
                "branchProtectionRule { requiredStatusCheckContexts requiredStatusChecks { context } } } "
            ));
        }
    }

    /// Every `{` the queries open is closed.
    #[test]
    fn queries_balance_their_braces() {
        for q in [
            OPEN_PRS_QUERY,
            ONE_PR_QUERY,
            THREADS_QUERY,
            OPEN_PRS_QUEUE_QUERY,
            ONE_PR_QUEUE_QUERY,
        ] {
            assert_eq!(q.matches('{').count(), q.matches('}').count(), "{q}");
        }
    }

    #[test]
    fn queue_variants_add_only_the_mq_fragment() {
        for (plain, queue) in [
            (OPEN_PRS_QUERY, OPEN_PRS_QUEUE_QUERY),
            (ONE_PR_QUERY, ONE_PR_QUEUE_QUERY),
        ] {
            assert!(!plain.contains("mergeQueueEntry") && !plain.contains("...Mq"));
            assert!(queue.contains("...Cr ...Mq"));
            assert!(queue.contains("mergeQueueEntry { state position enqueuedAt }"));
            assert!(queue.contains("RemovedFromMergeQueueEvent { id createdAt reason"));
            assert!(queue.contains("lastPush: timelineItems(last: 1, itemTypes: [REMOVED_FROM_MERGE_QUEUE_EVENT, HEAD_REF_FORCE_PUSHED_EVENT, PULL_REQUEST_COMMIT])"));
            assert_eq!(
                queue
                    .replace(" ...Mq", "")
                    .replace(&format!(" {}", queue_fragment!()), ""),
                plain
            );
        }
    }
}
