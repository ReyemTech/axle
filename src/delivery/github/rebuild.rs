//! Auto-restack on GitHub (`delivery::engine::auto_restack`): the reads that plan it and the
//! Git Data API writes that rebuild a child PR's commits onto its parent's new head, then
//! the lease-guarded branch move (GraphQL `updateRefs` with `beforeOid`). Every request goes
//! with the write credential (`TokenPurpose::Merge`) through the client's own helpers, so
//! the token stays in the `Authorization` header and no error carries it.

use std::time::Instant;

use async_trait::async_trait;
use reqwest::Method;
use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::super::credentials::TokenPurpose;
use super::{GhError, GithubClient, sha_segment};
use crate::delivery::engine::auto_restack::{
    ChildCommit, FILES_CAP, MAX_COMMITS, Overlay, RestackAsk, RestackPlan, Restacker, TreeEntry,
    plan,
};
use crate::delivery::engine::perform::gh_class;

#[derive(Deserialize)]
struct WireCompare {
    status: String,
    #[serde(default)]
    behind_by: u64,
    #[serde(default)]
    total_commits: usize,
    #[serde(default)]
    commits: Vec<WireCommit>,
}

#[derive(Deserialize)]
struct WireCommit {
    sha: String,
    #[serde(default)]
    parents: Vec<serde_json::Value>,
    commit: WireCommitBody,
}

#[derive(Deserialize)]
struct WireCommitBody {
    message: String,
    tree: WireSha,
    author: serde_json::Value,
}

#[derive(Deserialize)]
struct WireSha {
    sha: String,
}

#[derive(Deserialize)]
struct WireFiles {
    #[serde(default)]
    files: Vec<WireFile>,
}

#[derive(Deserialize)]
struct WireFile {
    filename: String,
    previous_filename: Option<String>,
}

#[derive(Deserialize)]
struct WireTree {
    #[serde(default)]
    truncated: bool,
    tree: Vec<TreeEntry>,
}

#[derive(Deserialize)]
struct Gql<T> {
    data: Option<T>,
    errors: Option<Vec<serde_json::Value>>,
}

#[derive(Deserialize)]
struct RepoId {
    repository: Option<NodeId>,
}

#[derive(Deserialize)]
struct NodeId {
    id: String,
}

const REPO_ID: &str =
    "query($owner: String!, $name: String!) { repository(owner: $owner, name: $name) { id } }";
// `updateRefs` and `RefUpdate.beforeOid` are in GitHub's public GraphQL schema (checked by
// introspection against api.github.com on 2026-12-17); `beforeOid` is the lease.
const UPDATE_REFS: &str =
    "mutation($input: UpdateRefsInput!) { updateRefs(input: $input) { clientMutationId } }";

fn class(e: &GhError) -> String {
    gh_class(e)
}

impl GithubClient {
    async fn rebuild_send<T: DeserializeOwned>(
        &self,
        ask: &RestackAsk<'_>,
        method: Method,
        suffix: &str,
        body: Option<serde_json::Value>,
    ) -> Result<T, String> {
        let bytes = self
            .label_request(ask.repo, method, suffix, body)
            .await
            .map_err(|e| class(&e))?;
        serde_json::from_slice(&bytes).map_err(|_| "decode".to_string())
    }

    async fn rebuild_graphql<T: DeserializeOwned>(
        &self,
        ask: &RestackAsk<'_>,
        query: &str,
        variables: serde_json::Value,
    ) -> Result<T, String> {
        let out: Gql<T> = self
            .graphql(ask.repo, TokenPurpose::Merge, query, variables)
            .await
            .map_err(|e| class(&e))?;
        if out.errors.is_some_and(|e| !e.is_empty()) {
            // A `beforeOid` that no longer matches (the branch moved) lands here.
            return Err("refused".into());
        }
        out.data.ok_or_else(|| "decode".to_string())
    }

    async fn tree(
        &self,
        ask: &RestackAsk<'_>,
        sha: &str,
    ) -> Result<Option<Vec<TreeEntry>>, String> {
        let t: WireTree = self
            .rebuild_send(
                ask,
                Method::GET,
                &format!("git/trees/{sha}?recursive=1"),
                None,
            )
            .await?;
        Ok((!t.truncated).then_some(t.tree))
    }
}

fn checked(ask: &RestackAsk<'_>) -> Result<(), String> {
    let shas = [ask.old_parent, ask.new_parent, ask.child_head];
    if shas.iter().all(|s| sha_segment(s)) && !ask.branch.is_empty() {
        Ok(())
    } else {
        Err("invalid".into())
    }
}

#[async_trait]
impl Restacker for GithubClient {
    async fn plan(&self, ask: &RestackAsk<'_>) -> Result<RestackPlan, String> {
        checked(ask)?;
        let cmp: WireCompare = self
            .rebuild_send(
                ask,
                Method::GET,
                &format!("compare/{}...{}", ask.old_parent, ask.child_head),
                None,
            )
            .await?;
        if cmp.status != "ahead" || cmp.behind_by != 0 {
            return Ok(RestackPlan::Fallback(
                "the PR's branch does not hold the parent's old head".into(),
            ));
        }
        if cmp.total_commits > MAX_COMMITS || cmp.commits.len() != cmp.total_commits {
            return Ok(RestackPlan::Fallback(format!(
                "the PR has more than {MAX_COMMITS} commits of its own"
            )));
        }
        let mut commits = Vec::with_capacity(cmp.commits.len());
        for c in cmp.commits {
            if !sha_segment(&c.sha) {
                return Err("decode".into());
            }
            let files: WireFiles = self
                .rebuild_send(
                    ask,
                    Method::GET,
                    &format!("commits/{}?per_page={FILES_CAP}", c.sha),
                    None,
                )
                .await?;
            if files.files.len() >= FILES_CAP {
                return Ok(RestackPlan::Fallback(format!(
                    "commit {} changes too many files to check",
                    &c.sha[..c.sha.len().min(7)]
                )));
            }
            commits.push(ChildCommit {
                paths: files
                    .files
                    .into_iter()
                    .flat_map(|f| std::iter::once(f.filename).chain(f.previous_filename))
                    .collect(),
                sha: c.sha,
                tree: c.commit.tree.sha,
                message: c.commit.message,
                author: c.commit.author,
                parents: c.parents.len(),
            });
        }
        let (Some(old), Some(new)) = (
            self.tree(ask, ask.old_parent).await?,
            self.tree(ask, ask.new_parent).await?,
        ) else {
            return Ok(RestackPlan::Fallback(
                "the parent's tree is too large to compare".into(),
            ));
        };
        Ok(plan(commits, &old, &new))
    }

    async fn build(
        &self,
        ask: &RestackAsk<'_>,
        commits: &[ChildCommit],
        overlay: &[Overlay],
    ) -> Result<String, String> {
        checked(ask)?;
        let entries: Vec<serde_json::Value> = overlay
            .iter()
            .map(|o| {
                serde_json::json!({ "path": o.path, "mode": o.mode, "type": o.kind, "sha": o.sha })
            })
            .collect();
        let mut base = ask.new_parent.to_string();
        for c in commits {
            let tree = if entries.is_empty() {
                c.tree.clone()
            } else {
                let t: WireSha = self
                    .rebuild_send(
                        ask,
                        Method::POST,
                        "git/trees",
                        Some(serde_json::json!({ "base_tree": c.tree, "tree": entries })),
                    )
                    .await?;
                t.sha
            };
            let made: WireSha = self
                .rebuild_send(
                    ask,
                    Method::POST,
                    "git/commits",
                    Some(serde_json::json!({
                        "message": c.message,
                        "tree": tree,
                        "parents": [base],
                        "author": c.author,
                    })),
                )
                .await?;
            if !sha_segment(&made.sha) {
                return Err("decode".into());
            }
            base = made.sha;
        }
        Ok(base)
    }

    async fn push(&self, ask: &RestackAsk<'_>, head: &str) -> Result<(), String> {
        checked(ask)?;
        if !sha_segment(head) {
            return Err("invalid".into());
        }
        let repo: RepoId = self
            .rebuild_graphql(
                ask,
                REPO_ID,
                serde_json::json!({ "owner": ask.repo.owner, "name": ask.repo.name }),
            )
            .await?;
        let id = repo.repository.ok_or_else(|| "not_found".to_string())?.id;
        if Instant::now() > ask.deadline {
            return Err("deadline".into());
        }
        // The lease: GitHub moves the branch only while it still points at `child_head`.
        let _: serde_json::Value = self
            .rebuild_graphql(
                ask,
                UPDATE_REFS,
                serde_json::json!({ "input": {
                    "repositoryId": id,
                    "refUpdates": [{
                        "name": format!("refs/heads/{}", ask.branch),
                        "beforeOid": ask.child_head,
                        "afterOid": head,
                        "force": true,
                    }],
                }}),
            )
            .await?;
        Ok(())
    }
}
