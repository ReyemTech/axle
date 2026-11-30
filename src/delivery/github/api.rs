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
