//! The owner's request to merge a ready run of PRs (**Merge** on a Needs you "Ready to
//! merge" card, or `POST /v1/operator/tasks/{id}/merge`). Pure: marks and a file list in, a
//! judgement out.
//!
//! Pressing Merge writes one engine mark per PR of the run ([`OWNER_MERGE_RULE`], head
//! [`OWNER_MERGE_HEAD`]): `{intent, run, scope, at, via}`, where `intent` is the request's id,
//! `run` the PR numbers that were ready when it was pressed (bottom first), `scope` the PR's
//! changes then ([`Scope`], as an approval holds them) and `via` the operator token, when
//! pressed from a device. Cancel writes `{intent: null}`. Auto-merge's rule then does the
//! merging: a PR with a current mark passes its gate 1 (auto-merge off, shadow or paused),
//! gate 6 (risk) and gate 7 (release PR); every other gate still applies. A push beyond the
//! scope (the approval's rule, [`judge`]) lapses the mark, which stops the run.

use serde::{Deserialize, Serialize};

use super::approval::{Judgement, Scope, judge, lapse_words};
use super::model::ChangedFile;
use crate::store::EngineMark;

/// The rule an owner-merge mark is recorded under.
pub const OWNER_MERGE_RULE: &str = "owner_merge";
/// The mark's `head_sha`: a request is for the PR, its scope says which head.
pub const OWNER_MERGE_HEAD: &str = "any";
/// The words a lapsed request's gate reason carries after "PR #n ".
pub const CHANGED_WORDS: &str = "changed since your merge request";

/// One PR's part of a merge request, as its mark holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerMerge {
    /// The request's id (a UUID): every PR of one press carries the same.
    pub intent: String,
    /// The PRs of the run, bottom first.
    pub run: Vec<i64>,
    pub scope: Scope,
    /// When it was pressed (RFC 3339).
    #[serde(default)]
    pub at: Option<String>,
    /// The operator token it was pressed through, when a device pressed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
}

/// The PR's standing merge request: its newest [`OWNER_MERGE_RULE`] mark, when that holds an
/// intent and reads. `None`: never asked, or cancelled.
pub fn requested(marks: &[EngineMark]) -> Option<OwnerMerge> {
    let m = marks
        .iter()
        .filter(|m| m.rule == OWNER_MERGE_RULE)
        .max_by_key(|m| m.created_at)?;
    m.detail.get("intent")?.as_str()?;
    serde_json::from_value(m.detail.clone()).ok()
}

/// The PR's merge request judged against its changed `files` now: `Ok` while it holds,
/// `Err(why)` once a push went beyond its scope (the words after
/// "PR #n changed since your merge request: "). `None`: no request.
pub fn judged(
    marks: &[EngineMark],
    files: &[ChangedFile],
    files_complete: bool,
    max_growth: i64,
) -> Option<Result<OwnerMerge, String>> {
    let r = requested(marks)?;
    let j = judge(&r.scope, files, files_complete, max_growth);
    Some(match j {
        Judgement::Kept { .. } => Ok(r),
        lapsed => Err(lapse_words(&lapsed, 5).unwrap_or_default()),
    })
}

/// Whether the PR's merge request holds for its changes now.
pub fn current(marks: &[EngineMark], files: &[ChangedFile], complete: bool, growth: i64) -> bool {
    matches!(judged(marks, files, complete, growth), Some(Ok(_)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::PrKey;

    fn file(path: &str, additions: i64) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            additions,
            deletions: 0,
            change: "modified".into(),
            previous_path: None,
        }
    }

    fn mark(detail: serde_json::Value, secs: i64) -> EngineMark {
        EngineMark {
            key: PrKey {
                forge: "github".into(),
                host: "github.com".into(),
                repo_path: "acme/web".into(),
                number: 1,
            },
            head_sha: OWNER_MERGE_HEAD.into(),
            rule: OWNER_MERGE_RULE.into(),
            detail,
            created_at: time::OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(secs),
        }
    }

    #[test]
    fn a_request_holds_until_a_push_leaves_its_scope_and_cancel_ends_it() {
        let files = [file("docs/a.md", 10)];
        let scope = Scope::new("aaaa", &files, true, Vec::new());
        let asked = mark(
            serde_json::json!({ "intent": "r1", "run": [1, 2], "scope": scope }),
            1,
        );
        let r = requested(std::slice::from_ref(&asked)).unwrap();
        assert_eq!((r.intent.as_str(), r.run.as_slice()), ("r1", &[1, 2][..]));
        assert!(current(std::slice::from_ref(&asked), &files, true, 25));
        // In scope, a little bigger: kept.
        assert!(current(
            std::slice::from_ref(&asked),
            &[file("docs/a.md", 20)],
            true,
            25
        ));
        // Another file: lapsed, with the words.
        let why = judged(
            std::slice::from_ref(&asked),
            &[file("docs/a.md", 10), file("Cargo.toml", 1)],
            true,
            25,
        )
        .unwrap()
        .unwrap_err();
        assert!(
            why.contains("1 file outside the approved scope (`Cargo.toml`)"),
            "{why}"
        );
        // The newest mark wins: a cancel ends it.
        let cancelled = mark(serde_json::json!({ "intent": null }), 2);
        assert_eq!(requested(&[asked, cancelled]), None);
    }
}
