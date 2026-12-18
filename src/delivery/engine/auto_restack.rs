//! Auto-restack (`delivery.auto_restack`): when a stacked parent PR is force-pushed, the
//! projector may rebase a child PR onto the parent's new head itself instead of only telling
//! its owner how. It does so only when the result is certain, and never resolves a conflict.
//!
//! How, without a clone: Axle's container image has no `git`, so the rebase is rebuilt with
//! GitHub's Git Data API. A child's own commits (those since the parent's old head) apply
//! onto the new head without any merge when no path they change is a path the parent's
//! rewrite changed (old head's tree against new head's tree; a path and a directory holding
//! it count as the same). Each commit is then its own tree with the rewritten paths taken
//! from the new head: one `POST git/trees` (base tree plus those entries) and one
//! `POST git/commits` per commit, no merge and no temporary branch. The branch moves with
//! GraphQL `updateRefs`, whose `beforeOid` is a true compare-and-swap: the push lands only if
//! the branch is still at the exact head Axle planned from (`--force-with-lease`). Any other
//! case (overlapping paths, a merge commit, too many commits or paths, a truncated read, an
//! error, a refused lease) falls back to the restack note.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;

use crate::delivery::links::RepoRef;

/// The most commits of its own a child may have to be restacked automatically.
pub const MAX_COMMITS: usize = 20;
/// The most paths a parent rewrite may change for an automatic restack.
pub const MAX_OVERLAY: usize = 1000;
/// The files one commit read asks for (`per_page`); a full page may have more after it.
pub const FILES_CAP: usize = 100;
/// The longest one restack may take from the start of its check: the check is cut off at
/// it, and the branch is not moved once it has passed.
pub const DEADLINE: Duration = Duration::from_secs(60);
/// The engine log's rule id for these decisions.
pub const RULE: &str = "auto_restack";

/// One restack to plan or perform.
#[derive(Debug, Clone, Copy)]
pub struct RestackAsk<'a> {
    pub repo: &'a RepoRef,
    /// The child's head branch (without `refs/heads/`).
    pub branch: &'a str,
    pub old_parent: &'a str,
    pub new_parent: &'a str,
    /// The child head Axle last saw: the plan reads from it and the push leases on it.
    pub child_head: &'a str,
    /// When the check started plus [`DEADLINE`]: no ref moves after it.
    pub deadline: std::time::Instant,
}

/// One entry of a recursive tree read (`GET git/trees/{sha}?recursive=1`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TreeEntry {
    pub path: String,
    pub mode: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub sha: String,
}

/// One of the child's own commits, oldest first.
#[derive(Debug, Clone, PartialEq)]
pub struct ChildCommit {
    pub sha: String,
    pub tree: String,
    pub message: String,
    /// GitHub's `{name, email, date}`, kept as the rebuilt commit's author.
    pub author: serde_json::Value,
    pub parents: usize,
    /// The paths the commit changes (a rename's old path too).
    pub paths: Vec<String>,
}

/// A path the parent's rewrite changed, as the new head has it (`sha` `None`: deleted).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Overlay {
    pub path: String,
    pub mode: String,
    pub kind: String,
    pub sha: Option<String>,
}

/// What a restack would do.
#[derive(Debug, Clone, PartialEq)]
pub enum RestackPlan {
    /// The commits apply onto the new head without a conflict: rebuild them with `overlay`.
    Clean {
        commits: Vec<ChildCommit>,
        overlay: Vec<Overlay>,
    },
    /// Not certain to apply cleanly (why); the owner restacks from the note.
    Fallback(String),
}

/// Plans and performs a restack on the forge. Errors are short words safe to log (an error
/// class, never a credential).
#[async_trait]
pub trait Restacker: Send + Sync {
    /// Reads only.
    async fn plan(&self, ask: &RestackAsk<'_>) -> Result<RestackPlan, String>;
    /// Rebuilds `commits` onto the new parent head as new, unreferenced commits; the new
    /// head. Nothing a user sees changes.
    async fn build(
        &self,
        ask: &RestackAsk<'_>,
        commits: &[ChildCommit],
        overlay: &[Overlay],
    ) -> Result<String, String>;
    /// Moves the branch from `ask.child_head` to `head` with a lease, unless the deadline
    /// has passed.
    async fn push(&self, ask: &RestackAsk<'_>, head: &str) -> Result<(), String>;
}

/// Whether `a` and `b` are one path, or one is a directory holding the other.
fn overlaps(a: &str, b: &str) -> bool {
    let nested = |outer: &str, inner: &str| {
        inner.len() > outer.len()
            && inner.starts_with(outer)
            && inner.as_bytes()[outer.len()] == b'/'
    };
    a == b || nested(a, b) || nested(b, a)
}

/// The plan for `commits` (the child's own, oldest first) given the parent's old and new
/// trees (recursive reads, not truncated).
pub fn plan(commits: Vec<ChildCommit>, old: &[TreeEntry], new: &[TreeEntry]) -> RestackPlan {
    if commits.is_empty() {
        return RestackPlan::Fallback("the PR has no commits of its own to move".into());
    }
    if commits.len() > MAX_COMMITS {
        return RestackPlan::Fallback(format!(
            "the PR has more than {MAX_COMMITS} commits of its own"
        ));
    }
    if let Some(c) = commits.iter().find(|c| c.parents != 1) {
        return RestackPlan::Fallback(format!("commit {} is a merge commit", short(&c.sha)));
    }
    let blobs = |t: &[TreeEntry]| -> BTreeMap<String, TreeEntry> {
        t.iter()
            .filter(|e| e.kind != "tree")
            .map(|e| (e.path.clone(), e.clone()))
            .collect()
    };
    let (old, new) = (blobs(old), blobs(new));
    let mut overlay = Vec::new();
    for path in old
        .keys()
        .chain(new.keys().filter(|p| !old.contains_key(*p)))
    {
        match (old.get(path), new.get(path)) {
            (Some(o), Some(n)) if o == n => {}
            (_, Some(n)) => overlay.push(Overlay {
                path: path.clone(),
                mode: n.mode.clone(),
                kind: n.kind.clone(),
                sha: Some(n.sha.clone()),
            }),
            (Some(o), None) => overlay.push(Overlay {
                path: path.clone(),
                mode: o.mode.clone(),
                kind: o.kind.clone(),
                sha: None,
            }),
            (None, None) => {}
        }
    }
    if overlay.len() > MAX_OVERLAY {
        return RestackPlan::Fallback(format!(
            "the parent's rewrite changed more than {MAX_OVERLAY} paths"
        ));
    }
    for c in &commits {
        for p in &c.paths {
            if let Some(o) = overlay.iter().find(|o| overlaps(p, &o.path)) {
                return RestackPlan::Fallback(format!(
                    "the PR and the parent's rewrite both change `{}`",
                    o.path.replace('`', "")
                ));
            }
        }
    }
    RestackPlan::Clean { commits, overlay }
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(7)]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, sha: &str) -> TreeEntry {
        TreeEntry {
            path: path.into(),
            mode: "100644".into(),
            kind: "blob".into(),
            sha: sha.into(),
        }
    }

    fn commit(sha: &str, paths: &[&str]) -> ChildCommit {
        ChildCommit {
            sha: sha.into(),
            tree: format!("t{sha}"),
            message: "m".into(),
            author: serde_json::json!({}),
            parents: 1,
            paths: paths.iter().map(|p| (*p).to_string()).collect(),
        }
    }

    #[test]
    fn disjoint_paths_apply_cleanly_with_the_rewrite_as_overlay() {
        let old = [entry("a", "1"), entry("gone", "2"), entry("same", "3")];
        let new = [entry("a", "9"), entry("added", "4"), entry("same", "3")];
        let RestackPlan::Clean { overlay, .. } = plan(vec![commit("c1", &["b"])], &old, &new)
        else {
            panic!("expected clean");
        };
        let words: Vec<_> = overlay
            .iter()
            .map(|o| (o.path.as_str(), o.sha.as_deref()))
            .collect();
        assert_eq!(
            words,
            [("a", Some("9")), ("gone", None), ("added", Some("4"))]
        );
    }

    #[test]
    fn an_overlapping_path_or_directory_falls_back() {
        let old = [entry("src/a.rs", "1")];
        let new = [entry("src/a.rs", "2")];
        for paths in [&["src/a.rs"][..], &["src"][..]] {
            assert!(matches!(
                plan(vec![commit("c1", paths)], &old, &new),
                RestackPlan::Fallback(why) if why.contains("src/a.rs")
            ));
        }
        // `src/a.rsx` is not inside `src/a.rs`.
        assert!(matches!(
            plan(vec![commit("c1", &["src/a.rsx"])], &old, &new),
            RestackPlan::Clean { .. }
        ));
    }

    #[test]
    fn merge_commits_and_long_histories_fall_back() {
        let mut m = commit("c1", &["b"]);
        m.parents = 2;
        assert!(matches!(plan(vec![m], &[], &[]), RestackPlan::Fallback(_)));
        let many = (0..=MAX_COMMITS)
            .map(|i| commit(&i.to_string(), &[]))
            .collect();
        assert!(matches!(plan(many, &[], &[]), RestackPlan::Fallback(_)));
        assert!(matches!(plan(vec![], &[], &[]), RestackPlan::Fallback(_)));
    }
}
