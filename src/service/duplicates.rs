//! The warn-only duplicate check on task creation: a new task's title against its project's
//! live and recently done tasks (`Store::duplicate_candidates`), by title-word overlap, and
//! the paths its title and body name against live tasks' reservations.

use std::collections::{BTreeSet, HashMap};

use time::OffsetDateTime;

use crate::domain::{ProjectId, TaskId, TaskStatus};
use crate::service::wake::guards::normalise_title;
use crate::store::{DuplicateCandidate, Store, StoreResult, normalize_glob, overlaps_with};

/// The lowest score reported as a possible duplicate when `tasks.duplicate_min_score` is
/// not set.
pub const MIN_SCORE: f64 = 0.5;
/// At most this many path-like words of a new task are checked against reservations.
pub const MAX_PATH_TOKENS: usize = 20;
/// Added when a live task reserves a path the new task names: alone it meets the default bar.
const PATH_BOOST: f64 = 0.5;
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

/// The path-like words of `text` (anything with a `/` or a file extension, globs included),
/// stripped of quotes and trailing punctuation and normalised as reservations are; URLs,
/// words without a letter and ones no glob can hold are left out. At most
/// [`MAX_PATH_TOKENS`], first seen first.
pub fn path_tokens(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        let w = word
            .trim_start_matches(['`', '\'', '"', '(', '<'])
            .trim_end_matches(['`', '\'', '"', ')', '>', ',', ';', ':', '!', '?', '.']);
        if w.contains("://") || !w.chars().any(|c| c.is_ascii_alphabetic()) {
            continue;
        }
        let has_extension = w.rsplit_once('.').is_some_and(|(stem, ext)| {
            // `e.g` and `v0.5` are not file names; `*.rs` is.
            (stem.chars().count() >= 2 || stem.contains('*'))
                && (1..=10).contains(&ext.len())
                && ext.starts_with(|c: char| c.is_ascii_alphabetic())
                && ext.chars().all(|c| c.is_ascii_alphanumeric())
        });
        if !w.contains('/') && !has_extension {
            continue;
        }
        if let Ok(glob) = normalize_glob(w)
            && !out.contains(&glob)
        {
            out.push(glob);
            if out.len() == MAX_PATH_TOKENS {
                break;
            }
        }
    }
    out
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

/// The best [`MAX_HITS`] of `candidates` scoring at least `min_score`, best first (ties
/// keep the candidates' order); `exclude` (the new task itself) is skipped. A candidate in
/// `reserved` (why, e.g. "reserves a path you named: src/a.rs") reserves a path the new task names: it gets
/// [`PATH_BOOST`], capped at 1.0, and the why.
pub fn rank(
    title: &str,
    parent: Option<TaskId>,
    exclude: TaskId,
    candidates: &[DuplicateCandidate],
    reserved: &HashMap<TaskId, String>,
    min_score: f64,
) -> Vec<PossibleDuplicate> {
    let mut hits: Vec<PossibleDuplicate> = candidates
        .iter()
        .filter(|c| c.id != exclude)
        .filter_map(|c| {
            let mut s = score(title, parent, &c.title, c.parent_id);
            if let Some(why) = reserved.get(&c.id) {
                s.why = if s.score > 0.0 {
                    format!("{}; {why}", s.why)
                } else {
                    why.clone()
                };
                s.score = (s.score + PATH_BOOST).min(1.0);
            }
            (s.score >= min_score).then_some(PossibleDuplicate {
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

/// The tasks of `project` that look like a new task titled `title` (with `body`) under
/// `parent`: by title, and by the live reservations that overlap the paths it names, scored
/// against the project's `tasks.duplicate_min_score`.
pub async fn possible_duplicates(
    store: &dyn Store,
    project: ProjectId,
    title: &str,
    body: &str,
    parent: Option<TaskId>,
    exclude: TaskId,
    now: OffsetDateTime,
) -> StoreResult<Vec<PossibleDuplicate>> {
    let min_score = crate::service::settings::effective(store, Some(project))
        .await?
        .duplicate_min_score();
    let mut candidates = store.duplicate_candidates(project, now).await?;
    let mut reserved = HashMap::new();
    let paths = path_tokens(&format!("{title}\n{body}"));
    if !paths.is_empty() {
        let live = store.live_reservations(Some(project), now).await?;
        for o in overlaps_with(exclude, project, &paths, &live) {
            // Name the caller's own path: their glob is peer text, and `why` is not framed.
            let Some(path) = o.mine.first() else {
                continue;
            };
            reserved.insert(o.task.id, format!("reserves a path you named: {path}"));
            if !candidates.iter().any(|c| c.id == o.task.id) {
                candidates.push(DuplicateCandidate {
                    id: o.task.id,
                    title: o.task.title.clone(),
                    status: o.task.status,
                    parent_id: o.task.parent_id,
                });
            }
        }
    }
    Ok(rank(
        title,
        parent,
        exclude,
        &candidates,
        &reserved,
        min_score,
    ))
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
    fn path_tokens_pick_paths_and_globs() {
        let t = path_tokens(
            "Fix `src/store/mod.rs`, tests/ui/*.rs and ./docs/ (see https://x.io/a.md); \
             Cargo.toml *.sql e.g. v0.5 1/2 and/or src/store/mod.rs.",
        );
        assert_eq!(
            t,
            [
                "src/store/mod.rs",
                "tests/ui/*.rs",
                "docs/**",
                "Cargo.toml",
                "*.sql",
                "and/or"
            ]
        );
        let many: String = (0..30).map(|i| format!("f{i}.rs ")).collect();
        assert_eq!(path_tokens(&many).len(), MAX_PATH_TOKENS);
        assert!(path_tokens("/etc/passwd ../x").is_empty());
    }

    #[test]
    fn a_reserved_path_boosts_and_adds() {
        let me = id();
        let titled = candidate("alpha beta gamma epsilon", None);
        let unrelated = candidate("zeta", None);
        let reserved = HashMap::from([
            (titled.id, "reserves src/a.rs".to_string()),
            (unrelated.id, "reserves src/**".to_string()),
        ]);
        let hits = rank(
            "alpha beta delta",
            None,
            me,
            &[unrelated.clone(), titled.clone()],
            &reserved,
            MIN_SCORE,
        );
        // 2 of 5 shared (0.4) plus 0.5; the path alone is 0.5.
        assert_eq!(hits[0].id, titled.id);
        assert!((hits[0].score - 0.9).abs() < 1e-9, "{hits:?}");
        assert_eq!(hits[0].why, "2 of 5 title words shared; reserves src/a.rs");
        assert_eq!((hits[1].id, hits[1].score), (unrelated.id, 0.5));
        assert_eq!(hits[1].why, "reserves src/**");
        // A higher bar drops the path-only match.
        let hits = rank(
            "alpha beta delta",
            None,
            me,
            &[unrelated, titled],
            &reserved,
            0.6,
        );
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn threshold_edge_and_cap_of_three() {
        let me = id();
        // Exactly 0.5 (2 of 4) is in; 0.4 (2 of 5) is out.
        let at = candidate("alpha beta gamma", None);
        let below = candidate("alpha beta epsilon zeta", None);
        let hits = rank(
            "alpha beta delta",
            None,
            me,
            &[at.clone(), below],
            &HashMap::new(),
            MIN_SCORE,
        );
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
        let hits = rank(
            "alpha beta delta",
            None,
            me,
            &many,
            &HashMap::new(),
            MIN_SCORE,
        );
        assert_eq!(hits.len(), MAX_HITS);
        assert!(hits.iter().all(|h| h.id != me && h.score == 1.0));
    }
}
