//! The warn-only duplicate check on task creation: a new task's title against its project's
//! live and recently done tasks (`Store::duplicate_candidates`), by title-word overlap.

use std::collections::BTreeSet;

use time::OffsetDateTime;

use crate::domain::{ProjectId, TaskId, TaskStatus};
use crate::service::wake::guards::normalise_title;
use crate::store::{DuplicateCandidate, Store, StoreResult};

/// The lowest score reported as a possible duplicate.
pub const MIN_SCORE: f64 = 0.5;
/// At most this many are reported, best first.
pub const MAX_HITS: usize = 3;
/// Added when both tasks have the same parent.
const PARENT_BOOST: f64 = 0.1;
/// Words of 3+ characters too common to say two titles are about the same thing.
const STOPWORDS: [&str; 10] = [
    "the", "and", "for", "with", "from", "into", "that", "this", "when", "not",
];

/// A task that looks like the new one.
#[derive(Debug, Clone, PartialEq)]
pub struct PossibleDuplicate {
    pub id: TaskId,
    pub status: TaskStatus,
    pub score: f64,
    /// Why it matched, written by the server (no peer text).
    pub why: String,
}

/// How alike two titles (and parents) are.
#[derive(Debug, Clone, PartialEq)]
pub struct Score {
    /// 0.0 to 1.0.
    pub score: f64,
    pub why: String,
}

/// A title's words: lowercased, split on anything but letters and digits, at least 3
/// characters, not a number, not a stopword.
pub fn tokens(title: &str) -> BTreeSet<String> {
    title
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 3)
        .filter(|w| !w.chars().all(|c| c.is_ascii_digit()))
        .filter(|w| !STOPWORDS.contains(w))
        .map(str::to_string)
        .collect()
}

/// The Jaccard overlap of the two titles' words (1.0 for the same normalised title), plus
/// [`PARENT_BOOST`] when both have the same parent, capped at 1.0.
pub fn score(
    title: &str,
    parent: Option<TaskId>,
    other: &str,
    other_parent: Option<TaskId>,
) -> Score {
    let (mut score, mut why) = if normalise_title(title) == normalise_title(other) {
        (1.0, "same title".to_string())
    } else {
        let (a, b) = (tokens(title), tokens(other));
        let shared = a.intersection(&b).count();
        let all = a.union(&b).count();
        // One shared word says little ("Fix CI" and "Fix UI"): a different title needs two.
        let jaccard = if shared < 2 {
            0.0
        } else {
            shared as f64 / all as f64
        };
        (jaccard, format!("{shared} of {all} title words shared"))
    };
    if parent.is_some() && parent == other_parent {
        score = (score + PARENT_BOOST).min(1.0);
        why.push_str("; same parent");
    }
    Score { score, why }
}

/// The best [`MAX_HITS`] of `candidates` scoring at least [`MIN_SCORE`], best first (ties
/// keep the candidates' order); `exclude` (the new task itself) is skipped.
pub fn rank(
    title: &str,
    parent: Option<TaskId>,
    exclude: TaskId,
    candidates: &[DuplicateCandidate],
) -> Vec<PossibleDuplicate> {
    let mut hits: Vec<PossibleDuplicate> = candidates
        .iter()
        .filter(|c| c.id != exclude)
        .filter_map(|c| {
            let s = score(title, parent, &c.title, c.parent_id);
            (s.score >= MIN_SCORE).then_some(PossibleDuplicate {
                id: c.id,
                status: c.status,
                score: s.score,
                why: s.why,
            })
        })
        .collect();
    hits.sort_by(|a, b| b.score.total_cmp(&a.score));
    hits.truncate(MAX_HITS);
    hits
}

/// The tasks of `project` that look like a new task titled `title` under `parent`.
pub async fn possible_duplicates(
    store: &dyn Store,
    project: ProjectId,
    title: &str,
    parent: Option<TaskId>,
    exclude: TaskId,
    now: OffsetDateTime,
) -> StoreResult<Vec<PossibleDuplicate>> {
    let candidates = store.duplicate_candidates(project, now).await?;
    Ok(rank(title, parent, exclude, &candidates))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> TaskId {
        uuid::Uuid::now_v7().into()
    }

    fn candidate(title: &str, parent: Option<TaskId>) -> DuplicateCandidate {
        DuplicateCandidate {
            id: id(),
            title: title.to_string(),
            status: TaskStatus::Open,
            parent_id: parent,
        }
    }

    #[test]
    fn tokens_drop_short_words_numbers_and_stopwords() {
        let t = tokens("Fix the PR #42 for CI: retry-on 500s, v2");
        let want: BTreeSet<String> = ["fix", "retry", "500s"].map(String::from).into();
        assert_eq!(t, want);
    }

    #[test]
    fn jaccard_counts_shared_over_all_words() {
        let s = score(
            "Add rate limiting login",
            None,
            "Add rate limiting signup",
            None,
        );
        // add, rate, limiting shared; login, signup not: 3 of 5.
        assert!((s.score - 0.6).abs() < 1e-9, "{s:?}");
        assert_eq!(s.why, "3 of 5 title words shared");
        assert_eq!(score("", None, "", None).score, 1.0);
        assert_eq!(score("a b", None, "c d", None).score, 0.0);
        // A single shared word is not enough, however short the titles.
        let s = score("Fix CI", None, "Fix UI", None);
        assert_eq!(
            (s.score, s.why.as_str()),
            (0.0, "1 of 1 title words shared")
        );
        assert_eq!(score("Fix docs", None, "Fix CI", None).score, 0.0);
    }

    #[test]
    fn same_normalised_title_scores_one_and_parent_caps() {
        let p = Some(id());
        let s = score("Ship it!", None, "  ship   IT", None);
        assert_eq!((s.score, s.why.as_str()), (1.0, "same title"));
        let s = score("Ship it!", p, "ship it", p);
        assert_eq!((s.score, s.why.as_str()), (1.0, "same title; same parent"));
    }

    #[test]
    fn same_parent_adds_a_tenth() {
        let p = Some(id());
        // 2 of 5 shared: 0.4, below the threshold alone, 0.5 with the parent.
        let (a, b) = ("alpha beta gamma", "alpha beta delta epsilon");
        assert!(score(a, None, b, None).score < MIN_SCORE);
        assert!(score(a, p, b, Some(id())).score < MIN_SCORE);
        let s = score(a, p, b, p);
        assert!((s.score - 0.5).abs() < 1e-9, "{s:?}");
        assert_eq!(s.why, "2 of 5 title words shared; same parent");
    }

    #[test]
    fn threshold_edge_and_cap_of_three() {
        let me = id();
        // Exactly 0.5 (2 of 4) is in; 0.4 (2 of 5) is out.
        let at = candidate("alpha beta gamma", None);
        let below = candidate("alpha beta epsilon zeta", None);
        let hits = rank("alpha beta delta", None, me, &[at.clone(), below]);
        assert_eq!(hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![at.id]);

        let mut many: Vec<_> = (0..5)
            .map(|_| candidate("alpha beta delta", None))
            .collect();
        many.push(candidate("alpha beta", None));
        let mine = DuplicateCandidate {
            id: me,
            ..candidate("alpha beta delta", None)
        };
        many.insert(0, mine);
        let hits = rank("alpha beta delta", None, me, &many);
        assert_eq!(hits.len(), MAX_HITS);
        assert!(hits.iter().all(|h| h.id != me && h.score == 1.0));
    }
}
