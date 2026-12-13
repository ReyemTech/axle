//! GitHub's stacked pull requests REST API, in one place: the request paths and bodies and
//! the response shape. Both the engine's read (`delivery::engine::github::stacks`) and the
//! write client (`client::GithubClient::{stack_for_pr, create_stack, add_to_stack, unstack}`)
//! build their requests from here, so a change in GitHub's shapes is one edit.
//!
//! Evidence (see `docs/superpowers/specs/2026-12-13-engine-stacks-design.md`):
//! - The two reads (`?pull_request=N`, `?per_page=&page=`) and the response shape were
//!   checked live against github.com, and so was the create (`POST /stacks` with
//!   `{"pull_requests": [..]}`, bottom to top), whose answer lists full PR objects (`url`,
//!   `id`, `head`, `base`, ...) instead of the list's short form; `RemoteStackPr` reads both.
//! - The add and the unstack follow the `gh stack` extension's client (github/gh-stack,
//!   `internal/github/github.go` at `80b6d6e`): `POST /stacks/{n}/add` with
//!   `{"pull_requests": [..]}`, bottom to top; `POST /stacks/{n}/unstack` with no body,
//!   answering `204` when the stack is gone and `200` with the remaining stack when merged or
//!   queued PRs stay in it. Axle has never sent them to a real repository.

use serde::{Deserialize, Serialize};

/// Stacks one list page asks for (GitHub's REST maximum).
pub const LIST_PER_PAGE: u32 = 100;

/// One stack as GitHub returns it. `number` is the human-facing stack number the write paths
/// address; `id` is internal.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RemoteStack {
    pub id: i64,
    pub number: i64,
    /// The branch the bottom PR targets.
    #[serde(default)]
    pub base: Option<RemoteStackBase>,
    /// `false` once every PR merged or the stack was closed.
    pub open: bool,
    /// Bottom to top.
    #[serde(default)]
    pub pull_requests: Vec<RemoteStackPr>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RemoteStackBase {
    #[serde(rename = "ref")]
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RemoteStackPr {
    pub number: i64,
    /// `open` or `closed` (a merged PR is `closed` with `merged_at` set).
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub merged_at: Option<String>,
    #[serde(default)]
    pub head: Option<RemoteStackHead>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RemoteStackHead {
    #[serde(rename = "ref")]
    pub name: String,
    pub sha: String,
}

impl RemoteStack {
    /// The PR numbers, bottom to top.
    pub fn members(&self) -> Vec<i64> {
        self.pull_requests.iter().map(|p| p.number).collect()
    }
}

/// The body of a create and of an add: PR numbers, bottom to top (for an add, only the new
/// ones, from just above the current top upward).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StackPulls<'a> {
    pub pull_requests: &'a [i64],
}

/// `GET /repos/{o}/{r}/stacks?pull_request={n}`: `[]` or the one stack holding PR `n`.
pub fn for_pr_path(owner: &str, name: &str, number: i64) -> String {
    format!("/repos/{owner}/{name}/stacks?pull_request={number}")
}

/// `GET /repos/{o}/{r}/stacks?per_page=&page=`: every stack, open or not, highest number
/// first. GitHub takes no state filter (`state=open` is ignored).
pub fn list_path(owner: &str, name: &str, page: u32) -> String {
    format!("/repos/{owner}/{name}/stacks?per_page={LIST_PER_PAGE}&page={page}")
}

/// `POST /repos/{o}/{r}/stacks` with `StackPulls`.
pub fn create_path(owner: &str, name: &str) -> String {
    format!("/repos/{owner}/{name}/stacks")
}

/// `POST /repos/{o}/{r}/stacks/{stack}/add` with `StackPulls`.
pub fn add_path(owner: &str, name: &str, stack: i64) -> String {
    format!("/repos/{owner}/{name}/stacks/{stack}/add")
}

/// `POST /repos/{o}/{r}/stacks/{stack}/unstack`, no body.
pub fn unstack_path(owner: &str, name: &str, stack: i64) -> String {
    format!("/repos/{owner}/{name}/stacks/{stack}/unstack")
}

/// What an unstack left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unstacked {
    /// `204`: no PR stayed, the stack is gone.
    Dissolved,
    /// `200`: GitHub kept the PRs it may not unstack (merged or queued); this is what stays.
    Remaining(RemoteStack),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shape `GET /stacks?pull_request=339` returned on github.com (trimmed of fields
    /// Axle ignores, which are kept here to show they are tolerated).
    const LIVE: &str = r#"[{"id":5077931,"number":347,"node_id":"PRS_kwDOV9vNP84ATXur",
        "url":"https://api.github.com/repos/ReyemTech/axle/stacks/347","base":{"ref":"main"},
        "open":true,"created_at":"2026-12-12T21:19:08Z","pull_requests":[
        {"number":339,"state":"open","draft":false,"merged_at":null,
         "head":{"ref":"ui/axl-7276afee-project-scope","sha":"c92fcbfe"}},
        {"number":343,"state":"closed","draft":false,"merged_at":"2026-12-13T02:34:11Z",
         "head":{"ref":"fix/axl-a57b4c30-held-ci-ui","sha":"dc477bc2"}}]}]"#;

    #[test]
    fn parses_the_live_shape() {
        let got: Vec<RemoteStack> = serde_json::from_str(LIVE).unwrap();
        assert_eq!(got.len(), 1);
        let s = &got[0];
        assert_eq!((s.id, s.number, s.open), (5077931, 347, true));
        assert_eq!(s.base.as_ref().unwrap().name, "main");
        assert_eq!(s.members(), vec![339, 343]);
        assert_eq!(
            s.pull_requests[1].merged_at.as_deref(),
            Some("2026-12-13T02:34:11Z")
        );
        assert_eq!(
            s.pull_requests[0].head.as_ref().unwrap().name,
            "ui/axl-7276afee-project-scope"
        );
        let none: Vec<RemoteStack> = serde_json::from_str("[]").unwrap();
        assert!(none.is_empty());
    }

    #[test]
    fn request_shapes() {
        assert_eq!(
            serde_json::to_string(&StackPulls {
                pull_requests: &[5, 6]
            })
            .unwrap(),
            r#"{"pull_requests":[5,6]}"#
        );
        assert_eq!(for_pr_path("a", "b", 7), "/repos/a/b/stacks?pull_request=7");
        assert_eq!(
            list_path("a", "b", 2),
            "/repos/a/b/stacks?per_page=100&page=2"
        );
        assert_eq!(create_path("a", "b"), "/repos/a/b/stacks");
        assert_eq!(add_path("a", "b", 9), "/repos/a/b/stacks/9/add");
        assert_eq!(unstack_path("a", "b", 9), "/repos/a/b/stacks/9/unstack");
    }
}
