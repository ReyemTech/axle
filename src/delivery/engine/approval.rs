//! The owner's approval of a high-risk pull request, and the scope rule that keeps it across
//! small in-scope pushes. Pure: a scope and a file list in, a judgement out.
//!
//! **Approve once.** Gate 6 of auto-merge leaves a high-risk PR to the owner. The owner may
//! approve it instead: the approval is an engine mark ([`APPROVAL_MARK_RULE`], one per PR,
//! head [`APPROVAL_MARK_HEAD`]) holding the PR's [`Scope`] at that moment: its changed files
//! with their line counts, and the task's declared paths copied then (a later `paths` edit
//! does not widen it). Each write replaces the mark's detail; withdrawing writes
//! `{"approved": false}`.
//!
//! **The scope rule** ([`judge`]). The approval is kept while every changed path (both ends
//! of a rename) is an approved file or matches an approved glob, and the changed lines
//! grew by at most `delivery.approval_max_growth` percent of the approved count, or by
//! [`GROWTH_FLOOR`] lines, whichever is more. An incomplete file list, now or at approval,
//! lapses it.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use super::model::ChangedFile;
use super::risk_tiers::TierGlob;
use crate::store::EngineMark;

/// The rule an approval mark is recorded under.
pub const APPROVAL_MARK_RULE: &str = "owner_approval";
/// The approval mark's `head_sha`: an approval is for the PR, its scope says which head.
pub const APPROVAL_MARK_HEAD: &str = "any";
/// The mark's detail fields: whether it approves, when (RFC 3339), and the [`Scope`].
pub const APPROVED: &str = "approved";
pub const APPROVED_AT: &str = "at";
pub const SCOPE: &str = "scope";
/// Growth in changed lines always allowed, whatever the percentage: a typo fix on a tiny PR
/// does not ask again.
pub const GROWTH_FLOOR: i64 = 20;
/// The words a lapsed approval's gate reason carries after "PR #n ", so the owner may
/// approve again.
pub const LAPSED_WORDS: &str = "changed since your approval";

/// One approved file and its line counts at approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeFile {
    pub path: String,
    pub additions: i64,
    pub deletions: i64,
    /// The path a renamed file had before: approved too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_path: Option<String>,
}

/// What the owner approved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    /// The head approved.
    pub head: String,
    pub files: Vec<ScopeFile>,
    /// Whether the file list was complete at approval.
    pub complete: bool,
    /// The task's declared paths (globs) at approval.
    pub paths: Vec<String>,
    /// Changed lines (additions plus deletions) at approval.
    pub lines: i64,
}

impl Scope {
    pub fn new(head: &str, files: &[ChangedFile], complete: bool, paths: Vec<String>) -> Self {
        Self {
            head: head.to_string(),
            files: files
                .iter()
                .map(|f| ScopeFile {
                    path: f.path.clone(),
                    additions: f.additions,
                    deletions: f.deletions,
                    previous_path: f.previous_path.clone(),
                })
                .collect(),
            complete,
            paths,
            lines: lines(files),
        }
    }
}

fn lines(files: &[ChangedFile]) -> i64 {
    files.iter().map(|f| f.additions + f.deletions).sum()
}

/// Whether an approval still holds for the PR as it is now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Judgement {
    /// In scope and under the growth threshold. `follow_up`: the files or their line counts
    /// changed since approval (a small follow-up push, not the approved state or a restack
    /// of it).
    Kept { follow_up: bool },
    /// The owner is asked again. `outside`: changed paths (a rename's old path too) outside
    /// the scope, in the PR's order; `incomplete`: a file list (now or at approval) was cut short.
    Lapsed {
        outside: Vec<String>,
        incomplete: bool,
        lines_then: i64,
        lines_now: i64,
    },
}

/// Judges `scope` against the PR's changed `files` now (`files_complete`: the list is
/// whole), with `max_growth` the allowed growth in percent of the approved lines.
pub fn judge(
    scope: &Scope,
    files: &[ChangedFile],
    files_complete: bool,
    max_growth: i64,
) -> Judgement {
    let lines_now = lines(files);
    let approved: HashSet<&str> = scope
        .files
        .iter()
        .flat_map(|f| std::iter::once(f.path.as_str()).chain(f.previous_path.as_deref()))
        .collect();
    let globs: Vec<TierGlob> = scope.paths.iter().map(|g| TierGlob::new(g)).collect();
    let in_scope = |p: &str| approved.contains(p) || globs.iter().any(|g| g.is_match(p));
    let outside: Vec<String> = files
        .iter()
        .flat_map(|f| std::iter::once(&f.path).chain(&f.previous_path))
        .filter(|p| !in_scope(p))
        .cloned()
        .collect();
    let incomplete = !scope.complete || !files_complete;
    let allowed = (scope.lines.saturating_mul(max_growth) / 100).max(GROWTH_FLOOR);
    if incomplete || !outside.is_empty() || lines_now - scope.lines > allowed {
        return Judgement::Lapsed {
            outside,
            incomplete,
            lines_then: scope.lines,
            lines_now,
        };
    }
    let same = scope.files.len() == files.len()
        && files.iter().all(|f| {
            scope.files.iter().any(|a| {
                a.path == f.path && a.additions == f.additions && a.deletions == f.deletions
            })
        });
    Judgement::Kept { follow_up: !same }
}

/// Why a lapsed judgement asks again, in words (after "PR #n changed since …: "), naming at
/// most `shown` of the paths outside the scope. `None` for a kept one.
pub fn lapse_words(j: &Judgement, shown: usize) -> Option<String> {
    let Judgement::Lapsed {
        outside,
        incomplete,
        lines_then,
        lines_now,
    } = j
    else {
        return None;
    };
    let mut outside = outside.clone();
    outside.dedup();
    let mut paths = outside
        .iter()
        .take(shown)
        .map(|p| format!("`{p}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let more = outside.len().saturating_sub(shown);
    if more > 0 {
        paths = format!("{paths}, and {more} more");
    }
    Some(if *incomplete {
        format!("file list incomplete; {lines_then} → {lines_now} changed lines")
    } else if outside.is_empty() {
        format!(
            "changed lines exceeded the approved growth; {lines_then} → {lines_now} changed lines"
        )
    } else {
        let noun = if outside.len() == 1 { "file" } else { "files" };
        format!(
            "{} {noun} outside the approved scope ({paths}); {lines_then} → {lines_now} changed lines",
            outside.len(),
        )
    })
}

/// The scope of the PR's standing approval: its newest [`APPROVAL_MARK_RULE`] mark, when
/// that approves and its scope reads. `None`: never approved, or withdrawn.
pub fn approval_of(marks: &[EngineMark]) -> Option<Scope> {
    let m = marks
        .iter()
        .filter(|m| m.rule == APPROVAL_MARK_RULE)
        .max_by_key(|m| m.created_at)?;
    if m.detail.get(APPROVED).and_then(|v| v.as_bool()) != Some(true) {
        return None;
    }
    serde_json::from_value(m.detail.get(SCOPE)?.clone()).ok()
}

/// Whether PR #`number`'s own auto-merge reason (`reason`, the newest decision's) is gate 6
/// asking the owner: high risk, or a lapsed approval. What a merge run says of a PR above
/// it ("; stops below PR #9: …") is that PR's, not this one's.
pub fn asks_approval(reason: &str, number: i64) -> bool {
    let own = reason
        .split("; stops below PR #")
        .next()
        .unwrap_or_default();
    own.contains(&format!("PR #{number} is high risk: "))
        || own.contains(&format!("PR #{number} {LAPSED_WORDS}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, additions: i64, deletions: i64) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            additions,
            deletions,
            change: "modified".into(),
            previous_path: None,
        }
    }

    fn scope(files: &[ChangedFile], paths: &[&str]) -> Scope {
        Scope::new(
            "aaaa",
            files,
            true,
            paths.iter().map(|p| p.to_string()).collect(),
        )
    }

    #[test]
    fn judge_table() {
        let base = [file("src/store/a.rs", 80, 20)]; // 100 lines
        let s = scope(&base, &["docs/**", "src/delivery"]);
        let kept = |f| Judgement::Kept { follow_up: f };
        let lapsed = |outside: &[&str], incomplete, now| Judgement::Lapsed {
            outside: outside.iter().map(|p| p.to_string()).collect(),
            incomplete,
            lines_then: 100,
            lines_now: now,
        };
        let renamed = ChangedFile {
            previous_path: Some("src/store/a.rs".into()),
            ..file("src/store/b.rs", 80, 20)
        };
        let cases: Vec<(&str, Vec<ChangedFile>, bool, Judgement)> = vec![
            ("unchanged (a restack)", base.to_vec(), true, kept(false)),
            (
                "small push on the same file",
                vec![file("src/store/a.rs", 90, 20)],
                true,
                kept(true),
            ),
            (
                "new file under a declared glob",
                vec![base[0].clone(), file("docs/x.md", 5, 0)],
                true,
                kept(true),
            ),
            (
                "a literal declared path covers its subtree",
                vec![base[0].clone(), file("src/delivery/y.rs", 5, 0)],
                true,
                kept(true),
            ),
            (
                "rename of an approved file into a declared path",
                vec![ChangedFile {
                    previous_path: Some("src/store/a.rs".into()),
                    ..file("src/delivery/a.rs", 80, 20)
                }],
                true,
                kept(true),
            ),
            (
                "rename of an approved file out of the scope",
                vec![renamed],
                true,
                lapsed(&["src/store/b.rs"], false, 100),
            ),
            (
                "rename into a declared path from outside the scope",
                vec![
                    base[0].clone(),
                    ChangedFile {
                        previous_path: Some("Cargo.toml".into()),
                        ..file("docs/c.md", 1, 0)
                    },
                ],
                true,
                lapsed(&["Cargo.toml"], false, 101),
            ),
            (
                "a file outside the scope",
                vec![base[0].clone(), file("Cargo.toml", 1, 1)],
                true,
                lapsed(&["Cargo.toml"], false, 102),
            ),
            (
                "grew past 25 percent",
                vec![file("src/store/a.rs", 106, 20)],
                true,
                lapsed(&[], false, 126),
            ),
            (
                "exactly 25 percent is kept",
                vec![file("src/store/a.rs", 105, 20)],
                true,
                kept(true),
            ),
            (
                "shrinking is kept",
                vec![file("src/store/a.rs", 10, 0)],
                true,
                kept(true),
            ),
            (
                "incomplete list now",
                base.to_vec(),
                false,
                lapsed(&[], true, 100),
            ),
        ];
        for (name, files, complete, want) in cases {
            assert_eq!(judge(&s, &files, complete, 25), want, "{name}");
        }
    }

    #[test]
    fn an_approved_rename_stays_approved() {
        let renamed = ChangedFile {
            previous_path: Some("src/store/a.rs".into()),
            ..file("src/store/b.rs", 1, 0)
        };
        let s = scope(std::slice::from_ref(&renamed), &[]);
        assert_eq!(
            judge(&s, &[renamed], true, 25),
            Judgement::Kept { follow_up: false }
        );
    }

    #[test]
    fn growth_floor_keeps_tiny_prs() {
        let s = scope(&[file("a.rs", 2, 0)], &[]);
        assert_eq!(
            judge(&s, &[file("a.rs", 22, 0)], true, 25),
            Judgement::Kept { follow_up: true }
        );
        assert!(matches!(
            judge(&s, &[file("a.rs", 23, 0)], true, 25),
            Judgement::Lapsed { .. }
        ));
    }

    #[test]
    fn incomplete_at_approval_always_lapses() {
        let s = Scope::new("aaaa", &[file("a.rs", 1, 0)], false, Vec::new());
        assert_eq!(
            judge(&s, &[file("a.rs", 1, 0)], true, 25),
            Judgement::Lapsed {
                outside: Vec::new(),
                incomplete: true,
                lines_then: 1,
                lines_now: 1
            }
        );
    }

    #[test]
    fn asks_approval_reads_the_prs_own_reason() {
        assert!(asks_approval(
            "PR #9 is high risk: `Cargo.toml` matches `Cargo.toml`",
            9
        ));
        assert!(asks_approval(
            "PR #9 changed since your approval: 1 file outside the approved scope",
            9
        ));
        assert!(!asks_approval(
            "PR #19 is high risk: `Cargo.toml` matches `Cargo.toml`",
            1
        ));
        assert!(!asks_approval(
            "merge PR #8; stops below PR #9: PR #9 is high risk: `a` matches `a`",
            8
        ));
        assert!(!asks_approval("CI is failing on PR #9", 9));
    }
}
