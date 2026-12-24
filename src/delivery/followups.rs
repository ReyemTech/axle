//! Delivery follow-ups: which merges into the default branch were reverted or fixed forward
//! within [`FOLLOWUP_WINDOW`]. Pure rules (no store, no IO): the delivery engine's merge
//! record parses a merged PR with them, both stores' writers link follow-ups with [`link`],
//! and the process metrics count with [`count`]. `docs/process-metrics.md` states the same
//! definitions.
//!
//! - A **merge** is a PR merged into the default branch; a release PR (source branch
//!   `release-plz-*`) is not one.
//! - A **revert** is a merged PR whose title starts with `Revert "` or matches
//!   `^revert(\(.+\))?!?:`, or whose body holds `This reverts commit <sha>` or
//!   `Reverts <repo>#N`. It follows up the merge whose merge commit is `<sha>` or whose
//!   number is `N`.
//! - A **fix-forward** is a merged non-revert PR whose title starts with `fix` (any case).
//!   It follows up, in this order, the most recent earlier merge of the same repo that its
//!   description names (`Fixes #N`, `Closes #N`, `Resolves #N`, `Follow-up to #N`: a
//!   `body` link), whose task its own task follows up (a child or a `follow-up` link: a
//!   `task` link), whose changed lines it changes again (its base-side ranges overlap the
//!   merge's new-side ranges in the same file: a `hunk` link; both sides must be recorded),
//!   or that shares a changed file with it (lockfiles and `CHANGELOG.md`
//!   ignored; no link: a possible follow-up, which the metrics do not count). A merge whose
//!   task its task follows up, when its task was created at or before that merge (planned
//!   work), is never followed up by it.
//! - Either one counts only when it merged within seven days after the merge it follows up
//!   (inclusive). Merges are ordered by `(merged_at, number)`.

use time::{Duration, OffsetDateTime};

/// How long after a merge a revert or fix-forward still counts against it.
pub const FOLLOWUP_WINDOW: Duration = Duration::days(7);

/// The source-branch prefix of release PRs, which are not merges for these metrics.
pub const RELEASE_BRANCH_PREFIX: &str = "release-plz-";

/// File names (any directory) a fix-forward's file overlap ignores: lockfiles and the
/// changelog, which nearly every change touches.
pub const IGNORED_FILES: &[&str] = &[
    "CHANGELOG.md",
    "Cargo.lock",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "bun.lockb",
    "bun.lock",
    "Gemfile.lock",
    "poetry.lock",
    "uv.lock",
    "Pipfile.lock",
    "composer.lock",
    "go.sum",
    "flake.lock",
    "mix.lock",
    "Package.resolved",
    "Podfile.lock",
    "pubspec.lock",
];

/// The shortest commit id a `This reverts commit` line links by.
pub const MIN_SHA: usize = 7;

/// How a merge was followed up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FollowupKind {
    Revert,
    FixForward,
}

impl FollowupKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FollowupKind::Revert => "revert",
            FollowupKind::FixForward => "fix_forward",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "revert" => Some(FollowupKind::Revert),
            "fix_forward" => Some(FollowupKind::FixForward),
            _ => None,
        }
    }
}

/// Who merged a PR, as far as Axle knows: from the task page (`ui`), by Axle's auto-merge
/// (`auto`), or anyone else on the forge (`forge`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergedByKind {
    Ui,
    Auto,
    Forge,
}

impl MergedByKind {
    pub fn as_str(self) -> &'static str {
        match self {
            MergedByKind::Ui => "ui",
            MergedByKind::Auto => "auto",
            MergedByKind::Forge => "forge",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "ui" => Some(MergedByKind::Ui),
            "auto" => Some(MergedByKind::Auto),
            "forge" => Some(MergedByKind::Forge),
            _ => None,
        }
    }
}

/// What a merged PR's title and body say it reverts or fixes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RevertMarks {
    pub is_revert: bool,
    /// The commit a `This reverts commit <sha>` line names (lowercase).
    pub sha: Option<String>,
    /// The PR a `Reverts <repo>#N` line names, in this repo.
    pub number: Option<i64>,
    /// The PRs of this repo the body names as fixed or followed up ([`fix_refs`]), sorted.
    pub refs: Vec<i64>,
}

/// How a fix-forward is linked to the merge it follows up (`None`: by a shared file only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FollowupLink {
    /// The fix's task is a child or a `follow-up` of the merge's task.
    Task,
    /// The fix's description names the merge (`Fixes #N`, `Follow-up to #N`).
    Body,
    /// The fix changes lines the merge changed: its base-side ranges overlap the merge's
    /// new-side ranges in the same file.
    Hunk,
}

impl FollowupLink {
    pub fn as_str(self) -> &'static str {
        match self {
            FollowupLink::Task => "task",
            FollowupLink::Body => "body",
            FollowupLink::Hunk => "hunk",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "task" => Some(FollowupLink::Task),
            "body" => Some(FollowupLink::Body),
            "hunk" => Some(FollowupLink::Hunk),
            _ => None,
        }
    }
}

/// The words before `#N` that make a description name a PR it fixes or follows up.
const REF_MARKS: &[&str] = &["fixes", "closes", "resolves", "follow-up to"];

/// Whether `line` may name a PR it fixes (a line a clipped description keeps).
pub fn has_ref_mark(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains('#') && REF_MARKS.iter().any(|m| lower.contains(m))
}

/// The PR numbers `body` names with `Fixes #N`, `Closes #N`, `Resolves #N` or `Follow-up
/// to #N` (any case; `<repo>#N` only for this `repo`), sorted and without duplicates.
pub fn fix_refs(body: &str, repo: &str) -> Vec<i64> {
    let lower = body.to_ascii_lowercase();
    let repo = repo.to_ascii_lowercase();
    let mut out = Vec::new();
    for mark in REF_MARKS {
        for (i, _) in lower.match_indices(mark) {
            if lower[..i].ends_with(|c: char| c.is_alphanumeric()) {
                continue;
            }
            let word = lower[i + mark.len()..]
                .trim_start_matches([' ', ':'])
                .split(|c: char| c.is_whitespace() || c == ',')
                .next()
                .unwrap_or("");
            let Some((named, number)) = word.split_once('#') else {
                continue;
            };
            let digits: String = number.chars().take_while(char::is_ascii_digit).collect();
            if (named.is_empty() || named == repo)
                && let Ok(n) = digits.parse()
            {
                out.push(n);
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// A source branch that makes a PR a release PR.
pub fn is_release_branch(source_branch: &str) -> bool {
    source_branch.starts_with(RELEASE_BRANCH_PREFIX)
}

/// `Revert "…` or `revert:` / `revert!:` / `revert(scope):` / `revert(scope)!:`.
pub fn is_revert_title(title: &str) -> bool {
    if title.starts_with("Revert \"") {
        return true;
    }
    let Some(rest) = title.strip_prefix("revert") else {
        return false;
    };
    let bang_colon = |s: &str| s.starts_with(':') || s.starts_with("!:");
    if bang_colon(rest) {
        return true;
    }
    // `(.+)`: any `)` after at least one character, followed by `:` or `!:`.
    rest.starts_with('(')
        && rest
            .char_indices()
            .skip(2)
            .any(|(i, c)| c == ')' && bang_colon(&rest[i + 1..]))
}

/// A title that starts with `fix`, in any case (`fix:`, `fix(ui):`, `Fix the …`).
pub fn is_fix_title(title: &str) -> bool {
    title
        .get(..3)
        .is_some_and(|p| p.eq_ignore_ascii_case("fix"))
}

/// Whether a changed file counts for a fix-forward's overlap (not a lockfile, not the
/// changelog).
pub fn counted_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    !IGNORED_FILES.contains(&name)
}

/// The commit `This reverts commit <sha>` names, when `<sha>` is at least `MIN_SHA` hex
/// characters.
fn reverted_sha(body: &str) -> Option<String> {
    const MARK: &str = "This reverts commit ";
    body.match_indices(MARK).find_map(|(i, _)| {
        let hex: String = body[i + MARK.len()..]
            .chars()
            .take_while(char::is_ascii_hexdigit)
            .take(40)
            .collect();
        (hex.len() >= MIN_SHA).then(|| hex.to_ascii_lowercase())
    })
}

/// The number `Reverts <repo>#N` names, when `<repo>` is `repo` (`owner/name`, any case).
fn reverted_number(body: &str, repo: &str) -> Option<i64> {
    const MARK: &str = "Reverts ";
    body.match_indices(MARK).find_map(|(i, _)| {
        if i > 0 && !body[..i].ends_with(char::is_whitespace) {
            return None;
        }
        let rest = &body[i + MARK.len()..];
        let word: &str = rest.split(char::is_whitespace).next().unwrap_or("");
        let (named, number) = word.split_once('#')?;
        let digits: String = number.chars().take_while(char::is_ascii_digit).collect();
        if !named.eq_ignore_ascii_case(repo) || digits.is_empty() {
            return None;
        }
        digits.parse().ok()
    })
}

/// What `title` and `body` say a merged PR of `repo` reverts.
pub fn revert_marks(title: &str, body: Option<&str>, repo: &str) -> RevertMarks {
    let sha = body.and_then(reverted_sha);
    let number = body.and_then(|b| reverted_number(b, repo));
    RevertMarks {
        is_revert: is_revert_title(title) || sha.is_some() || number.is_some(),
        sha,
        number,
        refs: body.map(|b| fix_refs(b, repo)).unwrap_or_default(),
    }
}

/// One merge as the linking reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeFacts {
    pub number: i64,
    pub merged_at: OffsetDateTime,
    pub merge_sha: Option<String>,
    pub title: String,
    pub is_release: bool,
    pub is_revert: bool,
    pub reverts_sha: Option<String>,
    pub reverts_number: Option<i64>,
    /// The counted changed files (see [`counted_path`]).
    pub files: Vec<String>,
    /// The merges its description names ([`fix_refs`]).
    pub refs: Vec<i64>,
    /// The merges whose task its own task follows up (a child or a `follow-up` link), each
    /// with whether that was planned: its task was created at or before that merge.
    pub task_of: Vec<(i64, bool)>,
    /// The merge commit's new-side changed ranges, `(path, start, end)` (1-based, inclusive);
    /// empty when not recorded.
    pub new_ranges: Vec<(String, u32, u32)>,
    /// The merge commit's base-side changed ranges, `(base path, start, end)`; empty when
    /// not recorded.
    pub base_ranges: Vec<(String, u32, u32)>,
}

/// Whether `fix` changes lines `m` changed: a base-side range of `fix` overlaps a new-side
/// range of `m` in the same file (inclusive bounds; touching ends overlap, adjacent ranges
/// do not).
fn hunks_overlap(fix: &MergeFacts, m: &MergeFacts) -> bool {
    fix.base_ranges.iter().any(|(p, s, e)| {
        m.new_ranges
            .iter()
            .any(|(mp, ms, me)| mp == p && s <= me && ms <= e)
    })
}

/// The merge a follow-up credits, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FollowUp {
    pub of: i64,
    pub kind: FollowupKind,
    /// A fix-forward's link; `None` for a revert and for a shared file only.
    pub link: Option<FollowupLink>,
}

fn sha_matches(named: &str, merge_sha: &str) -> bool {
    let (a, b) = (named.to_ascii_lowercase(), merge_sha.to_ascii_lowercase());
    a.len() >= MIN_SHA && b.len() >= MIN_SHA && (a.starts_with(&b) || b.starts_with(&a))
}

/// The merge `f` follows up among `merges` (the same repo's; `f` itself may be among them):
/// for a revert, the merge it names by commit or number; for a fix-forward, the most recent
/// merge it shares a counted file with. Only a merge before `f` (by `(merged_at, number)`)
/// and at most `FOLLOWUP_WINDOW` before it counts; release PRs neither follow up nor are
/// followed up.
pub fn link(f: &MergeFacts, merges: &[MergeFacts]) -> Option<FollowUp> {
    if f.is_release {
        return None;
    }
    let before = merges.iter().filter(|m| {
        !m.is_release
            && m.number != f.number
            && (m.merged_at, m.number) < (f.merged_at, f.number)
            && f.merged_at - m.merged_at <= FOLLOWUP_WINDOW
    });
    let latest = |it: &mut dyn Iterator<Item = &MergeFacts>| {
        it.max_by_key(|m| (m.merged_at, m.number)).map(|m| m.number)
    };
    if f.is_revert {
        let mut named = before.filter(|m| {
            f.reverts_number == Some(m.number)
                || f.reverts_sha
                    .as_deref()
                    .zip(m.merge_sha.as_deref())
                    .is_some_and(|(s, ms)| sha_matches(s, ms))
        });
        return latest(&mut named).map(|of| FollowUp {
            of,
            kind: FollowupKind::Revert,
            link: None,
        });
    }
    if !is_fix_title(&f.title) {
        return None;
    }
    // Planned work (a follow-up task created by the merge) never follows that merge up.
    let open: Vec<&MergeFacts> = before
        .filter(|m| !f.task_of.contains(&(m.number, true)))
        .collect();
    let pick = |keep: &dyn Fn(&MergeFacts) -> bool, link: Option<FollowupLink>| {
        latest(&mut open.iter().copied().filter(|m| keep(m))).map(|of| FollowUp {
            of,
            kind: FollowupKind::FixForward,
            link,
        })
    };
    pick(&|m| f.refs.contains(&m.number), Some(FollowupLink::Body))
        .or_else(|| {
            pick(
                &|m| f.task_of.contains(&(m.number, false)),
                Some(FollowupLink::Task),
            )
        })
        .or_else(|| pick(&|m| hunks_overlap(f, m), Some(FollowupLink::Hunk)))
        .or_else(|| pick(&|m| m.files.iter().any(|p| f.files.contains(p)), None))
}

/// Links every merge of `merges` at or after `from` (by `merged_at`) again: what each one
/// follows up now. `merges` must hold every merge of the repo from `FOLLOWUP_WINDOW` before
/// the earliest of them, so a writer that recorded a merge at `from` passes the repo's
/// merges in `[from - FOLLOWUP_WINDOW, from + FOLLOWUP_WINDOW]` and relinks those at or after
/// `from` (only they can credit it).
pub fn relink(merges: &[MergeFacts], from: OffsetDateTime) -> Vec<(i64, Option<FollowUp>)> {
    merges
        .iter()
        .filter(|m| m.merged_at >= from && m.merged_at <= from + FOLLOWUP_WINDOW)
        .map(|m| (m.number, link(m, merges)))
        .collect()
}

/// One merge as the metrics count it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeOutcome {
    pub repo: String,
    pub number: i64,
    pub merged_at: OffsetDateTime,
    pub reverted: bool,
    /// Fixed forward by a linked fix (a task, body or hunk link); a shared file alone does
    /// not count.
    pub fixed_forward: bool,
    /// Fixed forward by a fix with a hunk link (also counted in `fixed_forward`).
    pub fixed_by_hunk: bool,
}

/// The follow-up counts of the merges in one window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct FollowupCounts {
    /// Merges into the default branch (release PRs left out).
    pub merges: i64,
    /// Merges reverted or fixed forward within seven days, each counted once.
    pub followed_up: i64,
    pub reverted: i64,
    pub fixed_forward: i64,
    /// Merges fixed forward by a fix with a hunk link (part of `fixed_forward`).
    pub fixed_by_hunk: i64,
    /// File-only fix-forward candidates, not included in `followed_up`.
    pub possible_followups: i64,
    /// Merges with recorded changed-file data.
    pub file_records: i64,
}

impl FollowupCounts {
    /// Follow-ups per 1,000 merges (`None` without merges).
    pub fn rate(&self) -> Option<f64> {
        (self.merges > 0).then_some(self.followed_up as f64 * 1000.0 / self.merges as f64)
    }
}

/// The counts of the merges in `[from, to)`.
pub fn count(
    outcomes: &[MergeOutcome],
    from: OffsetDateTime,
    to: OffsetDateTime,
) -> FollowupCounts {
    let mut c = FollowupCounts::default();
    for o in outcomes
        .iter()
        .filter(|o| o.merged_at >= from && o.merged_at < to)
    {
        c.merges += 1;
        c.followed_up += i64::from(o.reverted || o.fixed_forward);
        c.reverted += i64::from(o.reverted);
        c.fixed_forward += i64::from(o.fixed_forward);
        c.fixed_by_hunk += i64::from(o.fixed_by_hunk);
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    const T0: OffsetDateTime = datetime!(2026-12-01 12:00 UTC);

    fn merge(number: i64, at: OffsetDateTime, title: &str, files: &[&str]) -> MergeFacts {
        MergeFacts {
            number,
            merged_at: at,
            merge_sha: Some(format!("{number:0>7}abcdef")),
            title: title.into(),
            is_release: false,
            is_revert: false,
            reverts_sha: None,
            reverts_number: None,
            files: files.iter().map(|s| s.to_string()).collect(),
            refs: Vec::new(),
            task_of: Vec::new(),
            new_ranges: Vec::new(),
            base_ranges: Vec::new(),
        }
    }

    #[test]
    fn revert_titles() {
        for t in [
            "Revert \"feat: add x\"",
            "revert: undo x",
            "revert!: undo x",
            "revert(ui): undo x",
            "revert(ui)!: undo x",
            "revert(a(b)): undo",
        ] {
            assert!(is_revert_title(t), "{t}");
        }
        for t in [
            "revert the thing",
            "Revert: x",
            "revert(): x",
            "revert(ui) x: y",
            "reverted: x",
            "feat: revert x",
            "Reverting \"x\"",
        ] {
            assert!(!is_revert_title(t), "{t}");
        }
    }

    #[test]
    fn revert_bodies() {
        let m = revert_marks(
            "Undo",
            Some("This reverts commit ABCDEF1234567890.\n\nmore"),
            "o/r",
        );
        assert_eq!(m.sha.as_deref(), Some("abcdef1234567890"));
        assert!(m.is_revert);
        let m = revert_marks("Undo", Some("This reverts commit abc12."), "o/r");
        assert_eq!(m, RevertMarks::default(), "too short a sha");
        let m = revert_marks("Revert \"x\"", Some("Reverts O/R#42\n"), "o/r");
        assert_eq!((m.is_revert, m.number), (true, Some(42)));
        let m = revert_marks("Undo", Some("Reverts other/repo#42"), "o/r");
        assert_eq!(m, RevertMarks::default(), "another repo's PR");
        let m = revert_marks("Undo", Some("NotReverts o/r#42"), "o/r");
        assert_eq!(m.number, None);
        let m = revert_marks("Undo", Some("Reverts o/r#"), "o/r");
        assert_eq!(m.number, None);
        let m = revert_marks("revert: x", None, "o/r");
        assert_eq!((m.is_revert, m.sha, m.number), (true, None, None));
    }

    #[test]
    fn fix_titles_and_paths() {
        assert!(is_fix_title("fix: x"));
        assert!(is_fix_title("Fix the login"));
        assert!(is_fix_title("fix(ui)!: x"));
        assert!(!is_fix_title("feat: fix x"));
        assert!(!is_fix_title("fi"));
        assert!(counted_path("src/main.rs"));
        assert!(!counted_path("Cargo.lock"));
        assert!(!counted_path("web/package-lock.json"));
        assert!(!counted_path("CHANGELOG.md"));
        assert!(counted_path("docs/CHANGELOG.md.bak"));
        assert!(is_release_branch("release-plz-2026-12-13T03-47-48Z"));
        assert!(!is_release_branch("feat/release-plz"));
    }

    #[test]
    fn revert_links_by_sha_or_number_within_window() {
        let m = merge(1, T0, "feat: x", &["a.rs"]);
        let mut by_sha = merge(2, T0 + Duration::days(1), "Undo", &[]);
        by_sha.is_revert = true;
        by_sha.reverts_sha = Some("0000001ab".into());
        let all = vec![m.clone(), by_sha.clone()];
        assert_eq!(
            link(&by_sha, &all),
            Some(FollowUp {
                of: 1,
                kind: FollowupKind::Revert,
                link: None
            })
        );
        let mut by_number = merge(3, T0 + FOLLOWUP_WINDOW, "Revert \"x\"", &[]);
        by_number.is_revert = true;
        by_number.reverts_number = Some(1);
        assert_eq!(link(&by_number, &all).map(|f| f.of), Some(1), "edge counts");
        by_number.merged_at = T0 + FOLLOWUP_WINDOW + Duration::seconds(1);
        assert_eq!(link(&by_number, &all), None, "past the window");
        let mut unlinked = merge(4, T0 + Duration::days(1), "revert: x", &["a.rs"]);
        unlinked.is_revert = true;
        assert_eq!(
            link(&unlinked, &all),
            None,
            "a revert is never a fix-forward"
        );
    }

    #[test]
    fn fix_forward_credits_most_recent_overlap() {
        let a = merge(1, T0, "feat: a", &["a.rs", "b.rs"]);
        let b = merge(2, T0 + Duration::hours(1), "feat: b", &["b.rs"]);
        let c = merge(3, T0 + Duration::hours(2), "feat: c", &["c.rs"]);
        let fix = merge(4, T0 + Duration::days(2), "fix: b", &["b.rs", "a.rs"]);
        let all = vec![a.clone(), b.clone(), c.clone(), fix.clone()];
        assert_eq!(
            link(&fix, &all),
            Some(FollowUp {
                of: 2,
                kind: FollowupKind::FixForward,
                link: None
            })
        );
        let not_fix = merge(5, T0 + Duration::days(2), "feat: more b", &["b.rs"]);
        assert_eq!(link(&not_fix, &all), None);
        let mut release = merge(6, T0 + Duration::days(1), "fix: release", &["b.rs"]);
        release.is_release = true;
        assert_eq!(
            link(&release, &all),
            None,
            "a release PR follows up nothing"
        );
        let late = merge(
            7,
            T0 + Duration::hours(1) + FOLLOWUP_WINDOW,
            "fix: b",
            &["b.rs"],
        );
        assert_eq!(
            link(&late, &[b.clone(), late.clone()]).map(|f| f.of),
            Some(2),
            "edge counts"
        );
        let later = merge(
            8,
            late.merged_at + Duration::microseconds(1),
            "fix: b",
            &["b.rs"],
        );
        let only_b = vec![b.clone(), later.clone()];
        assert_eq!(link(&later, &only_b), None, "past the window");
    }

    #[test]
    fn fix_refs_by_mark_and_repo() {
        let body =
            "Fixes #12, closes o/r#7.\nFollow-up to #3\nprefixes #9; Fixes other/x#5; resolves: #4";
        assert_eq!(fix_refs(body, "O/R"), [3, 4, 7, 12]);
        assert!(fix_refs("Fixes the bug", "o/r").is_empty());
        assert_eq!(revert_marks("fix: x", Some("Fixes #2"), "o/r").refs, [2]);
    }

    #[test]
    fn fix_forward_prefers_links_and_skips_planned_work() {
        let a = merge(1, T0, "feat: a", &["a.rs"]);
        let b = merge(2, T0 + Duration::hours(1), "feat: b", &["a.rs"]);
        let mut fix = merge(3, T0 + Duration::days(1), "fix: a", &["a.rs"]);
        let all = |f: &MergeFacts| vec![a.clone(), b.clone(), f.clone()];
        let ff = |of, link| {
            Some(FollowUp {
                of,
                kind: FollowupKind::FixForward,
                link,
            })
        };
        assert_eq!(link(&fix, &all(&fix)), ff(2, None), "file only: possible");
        fix.task_of = vec![(1, false)];
        assert_eq!(link(&fix, &all(&fix)), ff(1, Some(FollowupLink::Task)));
        fix.refs = vec![2];
        assert_eq!(link(&fix, &all(&fix)), ff(2, Some(FollowupLink::Body)));
        fix.refs = vec![];
        fix.task_of = vec![(1, true), (2, true)];
        assert_eq!(
            link(&fix, &all(&fix)),
            None,
            "planned work follows nothing up"
        );
        fix.files = vec![];
        fix.task_of = vec![];
        fix.refs = vec![1];
        assert_eq!(
            link(&fix, &all(&fix)),
            ff(1, Some(FollowupLink::Body)),
            "no shared file needed"
        );
    }

    #[test]
    fn fix_forward_hunk_links_need_overlapping_ranges() {
        let r = |p: &str, s, e| (p.to_string(), s, e);
        let mut a = merge(1, T0, "feat: a", &["a.rs", "b.rs"]);
        a.new_ranges = vec![r("a.rs", 10, 20), r("b.rs", 1, 3)];
        let b = merge(2, T0 + Duration::hours(1), "feat: b", &["a.rs"]);
        let mut fix = merge(3, T0 + Duration::days(1), "fix: a", &["a.rs"]);
        let got = |a: &MergeFacts, f: &MergeFacts| {
            link(f, &[a.clone(), b.clone(), f.clone()]).map(|l| (l.of, l.link))
        };
        assert_eq!(got(&a, &fix), Some((2, None)), "no ranges: file only");
        fix.base_ranges = vec![r("a.rs", 20, 22)];
        assert_eq!(
            got(&a, &fix),
            Some((1, Some(FollowupLink::Hunk))),
            "overlap beats the later file-only merge"
        );
        fix.base_ranges = vec![r("a.rs", 21, 25), r("a.rs", 1, 9)];
        assert_eq!(
            got(&a, &fix),
            Some((2, None)),
            "adjacent ranges do not overlap"
        );
        fix.base_ranges = vec![r("c.rs", 2, 2)];
        assert_eq!(got(&a, &fix), Some((2, None)), "another file's lines");
        fix.base_ranges = vec![r("b.rs", 2, 2)];
        fix.files = vec!["b.rs".into()];
        assert_eq!(got(&a, &fix), Some((1, Some(FollowupLink::Hunk))));
        a.new_ranges.clear();
        assert_eq!(got(&a, &fix), Some((1, None)), "the merge's ranges missing");
        let mut late = fix.clone();
        late.merged_at = T0 + Duration::days(8);
        a.new_ranges = vec![r("b.rs", 1, 3)];
        assert_eq!(got(&a, &late), None, "past the window");
        fix.task_of = vec![(1, false)];
        assert_eq!(
            got(&a, &fix),
            Some((1, Some(FollowupLink::Task))),
            "task first"
        );
    }

    #[test]
    fn same_time_orders_by_number() {
        let m = merge(1, T0, "feat: a", &["a.rs"]);
        let fix = merge(2, T0, "fix: a", &["a.rs"]);
        assert_eq!(link(&fix, &[m.clone(), fix.clone()]).map(|f| f.of), Some(1));
        assert_eq!(link(&m, &[m.clone(), fix.clone()]), None);
        let mut rel = merge(3, T0 - Duration::hours(1), "feat: release", &["a.rs"]);
        rel.is_release = true;
        let fix2 = merge(4, T0 + Duration::hours(1), "fix: a", &["a.rs"]);
        assert_eq!(
            link(&fix2, &[rel, fix2.clone()]),
            None,
            "release never credited"
        );
    }

    #[test]
    fn relink_covers_the_week_after() {
        let fix = merge(2, T0 + Duration::days(1), "fix: a", &["a.rs"]);
        let m = merge(1, T0, "feat: a", &["a.rs"]);
        let old = merge(3, T0 - Duration::days(1), "fix: a", &["a.rs"]);
        let got = relink(&[old, m, fix], T0);
        assert_eq!(
            got,
            vec![
                (1, None),
                (
                    2,
                    Some(FollowUp {
                        of: 1,
                        kind: FollowupKind::FixForward,
                        link: None
                    })
                )
            ]
        );
    }

    #[test]
    fn counts_and_rate() {
        let o = |n: i64, d: i64, reverted: bool, fixed_forward: bool| MergeOutcome {
            repo: "o/r".into(),
            number: n,
            merged_at: T0 + Duration::days(d),
            reverted,
            fixed_forward,
            fixed_by_hunk: false,
        };
        let all = [
            o(1, 0, true, true),
            o(2, 1, false, true),
            o(3, 2, false, false),
            o(4, 7, true, false),
        ];
        let c = count(&all, T0, T0 + Duration::days(7));
        assert_eq!(
            c,
            FollowupCounts {
                merges: 3,
                followed_up: 2,
                reverted: 1,
                fixed_forward: 2,
                ..FollowupCounts::default()
            }
        );
        assert!((c.rate().unwrap() - 666.666).abs() < 0.01);
        assert_eq!(count(&all, T0 - Duration::days(9), T0).rate(), None);
    }
}
