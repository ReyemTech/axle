//! Advisory file reservations (docs/superpowers/specs/2026-11-29-file-reservations-design.md):
//! the paths a task declares it will touch, their validation, the overlap rule and the types
//! both backends share. Reservations warn, they never block.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use globset::GlobBuilder;
use serde::Serialize;
use time::OffsetDateTime;

use crate::domain::{Actor, ProjectId, SessionId, Task, TaskId, TokenId};

/// Most globs one task may declare.
pub const MAX_PATHS: usize = 50;
/// Longest accepted glob, in characters.
pub const MAX_PATH_LEN: usize = 200;
/// Most alternatives one brace glob may expand to.
const MAX_ALTERNATIVES: usize = 64;

/// Where a reservation comes from: declared by the agent (`task_claim` / `task_update`
/// `paths`), or (step 2) the files a linked PR changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReservationSource {
    Declared,
    Pr,
}

impl ReservationSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Declared => "declared",
            Self::Pr => "pr",
        }
    }
}

impl FromStr for ReservationSource {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "declared" => Ok(Self::Declared),
            "pr" => Ok(Self::Pr),
            other => Err(format!("unknown ReservationSource {other:?}")),
        }
    }
}

impl fmt::Display for ReservationSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A refused `paths` list, in words for the agent.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct PathError(pub String);

/// The globs as stored: each validated and normalised, duplicates collapsed, sorted. The
/// rules: at most `MAX_PATHS`; each at most `MAX_PATH_LEN` characters, non-empty,
/// repo-relative (no leading `/`, no drive letter, no `~`), no `..` segment, no backslash,
/// whitespace or control character, at most `MAX_ALTERNATIVES` brace alternatives, and it
/// compiles with `globset`. A leading `./` and empty or `.` segments are dropped; a trailing
/// `/` reads as `/**`.
pub fn normalize_paths(raw: &[String]) -> Result<Vec<String>, PathError> {
    if raw.len() > MAX_PATHS {
        return Err(PathError(format!(
            "at most {MAX_PATHS} paths per task (got {}): reserve directories with `dir/**` \
             instead of listing every file",
            raw.len()
        )));
    }
    let mut out = BTreeSet::new();
    for p in raw {
        out.insert(normalize_one(p)?);
    }
    Ok(out.into_iter().collect())
}

/// One path: normalised first (`normalize`), then every check runs on the normalised form
/// (`validate`), so what passes is exactly what is stored, and passing it in again stores the
/// same thing. The MCP pre-check and `declare_paths` both go through here.
fn normalize_one(raw: &str) -> Result<String, PathError> {
    let p = raw.trim();
    if p.is_empty() {
        return Err(PathError("a path cannot be empty".into()));
    }
    // A cheap guard before any work; the limit itself applies to the normalised glob.
    if p.chars().count() > 4 * MAX_PATH_LEN {
        return Err(PathError(format!(
            "path {p:?}: longer than {MAX_PATH_LEN} characters"
        )));
    }
    let path = normalize(p);
    validate(&path).map_err(|why| {
        if path == p {
            PathError(format!("path {p:?}: {why}"))
        } else {
            PathError(format!("path {p:?} (normalised to {path:?}): {why}"))
        }
    })?;
    Ok(path)
}

/// The path's normal form: empty and `.` segments dropped (so a leading `./` goes), and a
/// trailing `/` read as `/**`. A leading `/` is kept, so `validate` still sees an absolute
/// path. Idempotent.
fn normalize(p: &str) -> String {
    let mut segments: Vec<&str> = p
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    if p.ends_with('/') && !segments.is_empty() && segments.last() != Some(&"**") {
        segments.push("**");
    }
    let joined = segments.join("/");
    if p.starts_with('/') {
        format!("/{joined}")
    } else {
        joined
    }
}

/// Every rule a stored glob meets, checked on its normal form; `Err` says why in words.
fn validate(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("names no path".into());
    }
    if path.chars().count() > MAX_PATH_LEN {
        return Err(format!("longer than {MAX_PATH_LEN} characters"));
    }
    if path.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(
            "contains whitespace or a control character; use `?` or `*` for a space".into(),
        );
    }
    if path.contains('\\') {
        return Err("use `/` as the separator (no backslashes)".into());
    }
    let b = path.as_bytes();
    if path.starts_with('/')
        || path.starts_with('~')
        || (b.len() > 1 && b[0].is_ascii_alphabetic() && b[1] == b':')
    {
        return Err("must be relative to the repository root, not absolute".into());
    }
    if path.split('/').any(|s| s == "..") {
        return Err("`..` segments are not allowed: name the path from the repository root".into());
    }
    if expand(path).len() > MAX_ALTERNATIVES {
        return Err(format!(
            "expands to more than {MAX_ALTERNATIVES} alternatives"
        ));
    }
    if let Err(e) = GlobBuilder::new(path).literal_separator(true).build() {
        return Err(format!("not a valid glob ({})", e.kind()));
    }
    Ok(())
}

/// Expands `{a,b}` alternatives (nested ones too), stopping once past `MAX_ALTERNATIVES`.
fn expand(pattern: &str) -> Vec<String> {
    let mut out = Vec::new();
    expand_into(pattern, &mut out);
    out
}

fn expand_into(pattern: &str, out: &mut Vec<String>) {
    if out.len() > MAX_ALTERNATIVES {
        return;
    }
    let Some(open) = pattern.find('{') else {
        out.push(pattern.to_string());
        return;
    };
    // The matching close brace and the top-level commas between them.
    let (mut depth, mut close, mut commas) = (0usize, None, Vec::new());
    for (i, c) in pattern[open..].char_indices() {
        let i = open + i;
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(i);
                    break;
                }
            }
            ',' if depth == 1 => commas.push(i),
            _ => {}
        }
    }
    let Some(close) = close else {
        // Unbalanced: left to `globset` to refuse.
        out.push(pattern.to_string());
        return;
    };
    let (head, tail) = (&pattern[..open], &pattern[close + 1..]);
    let mut start = open + 1;
    for end in commas.into_iter().chain(std::iter::once(close)) {
        expand_into(&format!("{head}{}{tail}", &pattern[start..end]), out);
        start = end + 1;
    }
}

/// One `/` segment of a glob.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Seg {
    /// `**`: zero or more segments.
    Any,
    Lit(String),
    /// A segment with `*`, `?` or a `[...]` class.
    Wild(String),
}

fn has_meta(s: &str) -> bool {
    s.contains(['*', '?', '['])
}

/// A glob's segments. A fully literal path also covers everything beneath it, like a git
/// pathspec: `src/store` reads as `src/store/**`.
fn segments(pattern: &str) -> Vec<Seg> {
    let mut segs: Vec<Seg> = pattern
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| match s {
            "**" => Seg::Any,
            s if has_meta(s) => Seg::Wild(s.to_string()),
            s => Seg::Lit(s.to_string()),
        })
        .collect();
    if segs.iter().all(|s| matches!(s, Seg::Lit(_))) {
        segs.push(Seg::Any);
    }
    segs
}

/// Whether the one-segment glob `pattern` matches `text`; a glob that does not compile is
/// taken to match (the rule errs towards warning).
fn seg_match(pattern: &str, text: &str) -> bool {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map(|g| g.compile_matcher().is_match(text))
        .unwrap_or(true)
}

/// Literal characters before the first wildcard.
fn literal_prefix(s: &str) -> &str {
    &s[..s.find(['*', '?', '[']).unwrap_or(s.len())]
}

/// Literal characters after the last wildcard (or class).
fn literal_suffix(s: &str) -> &str {
    &s[s.rfind(['*', '?', ']']).map_or(0, |i| i + 1)..]
}

/// Whether two segments can match the same name.
fn seg_meet(a: &Seg, b: &Seg) -> bool {
    match (a, b) {
        (Seg::Lit(x), Seg::Lit(y)) => x == y,
        (Seg::Lit(l), Seg::Wild(w)) | (Seg::Wild(w), Seg::Lit(l)) => seg_match(w, l),
        (Seg::Wild(x), Seg::Wild(y)) => {
            if seg_match(x, y) || seg_match(y, x) {
                return true;
            }
            let (px, py) = (literal_prefix(x), literal_prefix(y));
            let (sx, sy) = (literal_suffix(x), literal_suffix(y));
            (px.starts_with(py) || py.starts_with(px)) && (sx.ends_with(sy) || sy.ends_with(sx))
        }
        // `**` is handled by `intersect`.
        _ => true,
    }
}

/// Whether two segment sequences can match a common path (`dp[i][j]`: `a[i..]` and `b[j..]`).
fn intersect(a: &[Seg], b: &[Seg]) -> bool {
    let (n, m) = (a.len(), b.len());
    let mut dp = vec![vec![false; m + 1]; n + 1];
    for i in (0..=n).rev() {
        for j in (0..=m).rev() {
            dp[i][j] = if i == n && j == m {
                true
            } else if i < n && a[i] == Seg::Any {
                dp[i + 1][j] || (j < m && dp[i][j + 1])
            } else if j < m && b[j] == Seg::Any {
                dp[i][j + 1] || (i < n && dp[i + 1][j])
            } else if i < n && j < m {
                seg_meet(&a[i], &b[j]) && dp[i + 1][j + 1]
            } else {
                false
            };
        }
    }
    dp[0][0]
}

/// Whether two declared globs may name a common file. Pragmatic and conservative: it can
/// report an overlap no real file hits (two wildcard segments with compatible literal ends),
/// never miss one between plain globs. See the spec's decision 7.
pub fn globs_overlap(a: &str, b: &str) -> bool {
    let (xs, ys) = (expand(a), expand(b));
    xs.iter().any(|x| {
        let sx = segments(x);
        ys.iter().any(|y| intersect(&sx, &segments(y)))
    })
}

/// A task's declared paths, as a `declare_paths` write.
#[derive(Debug, Clone)]
pub struct PathsDeclaration<'a> {
    pub task: TaskId,
    /// The declaring session: it must hold the task. The rows name the task's holding agent.
    pub session: SessionId,
    pub actor: Actor,
    /// The new set, already through `normalize_paths`; replaces the declared set.
    pub paths: &'a [String],
    pub now: OffsetDateTime,
    pub token: Option<TokenId>,
}

/// A declaration that applied: the task, its declared set now and what changed. An unchanged
/// set records no event.
#[derive(Debug, Clone, PartialEq)]
pub struct PathsDeclared {
    pub task: Task,
    pub paths: Vec<String>,
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

impl PathsDeclared {
    pub fn changed(&self) -> bool {
        !self.added.is_empty() || !self.removed.is_empty()
    }
}

/// A task's live reservations of one source (see `Store::live_reservations`).
#[derive(Debug, Clone, PartialEq)]
pub struct LiveReservation {
    pub task: Task,
    pub source: ReservationSource,
    pub paths: Vec<String>,
}

/// Another live task whose reservations overlap `mine`: its globs that overlap (`theirs`) and
/// the ones of `mine` they overlap.
#[derive(Debug, Clone, PartialEq)]
pub struct Overlap {
    pub task: Task,
    pub theirs: Vec<String>,
    pub mine: Vec<String>,
}

/// The live tasks in `project`, other than `task`, whose reservations overlap `mine`, in
/// `live`'s order (one entry per task, whatever the sources).
pub fn overlaps_with(
    task: TaskId,
    project: ProjectId,
    mine: &[String],
    live: &[LiveReservation],
) -> Vec<Overlap> {
    let mut order = Vec::new();
    let mut by_task: BTreeMap<TaskId, (BTreeSet<String>, BTreeSet<String>)> = BTreeMap::new();
    for r in live {
        if r.task.id == task || r.task.project_id != project {
            continue;
        }
        for theirs in &r.paths {
            for m in mine {
                if globs_overlap(theirs, m) {
                    let e = by_task.entry(r.task.id).or_insert_with(|| {
                        order.push(r.task.clone());
                        Default::default()
                    });
                    e.0.insert(theirs.clone());
                    e.1.insert(m.clone());
                }
            }
        }
    }
    order
        .into_iter()
        .map(|t| {
            let (theirs, mine) = by_task.remove(&t.id).unwrap_or_default();
            Overlap {
                task: t,
                theirs: theirs.into_iter().collect(),
                mine: mine.into_iter().collect(),
            }
        })
        .collect()
}

/// The live paths of `task` in `live` (all sources), sorted.
pub fn paths_of(task: TaskId, live: &[LiveReservation]) -> Vec<String> {
    let set: BTreeSet<&String> = live
        .iter()
        .filter(|r| r.task.id == task)
        .flat_map(|r| &r.paths)
        .collect();
    set.into_iter().cloned().collect()
}

/// The `paths_declared` event's payload.
pub fn paths_payload(paths: &[String], added: &[String], removed: &[String]) -> serde_json::Value {
    serde_json::json!({ "paths": paths, "added": added, "removed": removed })
}

/// The `paths_declared` event's note: the set in words.
pub fn paths_note(paths: &[String]) -> String {
    if paths.is_empty() {
        "Cleared the declared paths".to_string()
    } else {
        format!("Declared paths: {}", paths.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn norm(p: &[&str]) -> Result<Vec<String>, PathError> {
        normalize_paths(&p.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn normalises_and_dedupes() {
        assert_eq!(
            norm(&["./src/store/**", "src//store/**", " tests/ui.rs ", "docs/"]).unwrap(),
            vec!["docs/**", "src/store/**", "tests/ui.rs"]
        );
        assert_eq!(norm(&["src/./a.rs"]).unwrap(), vec!["src/a.rs"]);
        assert_eq!(norm(&[]).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn refuses_bad_paths() {
        for bad in [
            "",
            "  ",
            "/etc/passwd",
            "C:/x",
            "~/x",
            "../x",
            "src/../x",
            "a b",
            "a\tb",
            "a\\b",
            "src/[",
            "./",
            ".",
        ] {
            assert!(norm(&[bad]).is_err(), "{bad:?} should be refused");
        }
        let long = "a".repeat(MAX_PATH_LEN + 1);
        assert!(norm(&[&long]).is_err());
        // The limit applies to the stored glob. Exactly at the limit is accepted.
        let at = "a".repeat(MAX_PATH_LEN);
        assert_eq!(norm(&[&at]).unwrap(), vec![at.clone()]);
        // A trailing `/` becomes `/**`: 198 + 1 typed characters store as 201.
        let dir = format!("{}/", "a".repeat(MAX_PATH_LEN - 2));
        let err = norm(&[&dir]).unwrap_err();
        assert!(err.0.contains("normalised to"), "{err}");
        // `dir/` storing exactly at the limit is accepted (197 + `/**`).
        let fits = format!("{}/", "a".repeat(MAX_PATH_LEN - 3));
        assert_eq!(norm(&[&fits]).unwrap()[0].chars().count(), MAX_PATH_LEN);
        // A leading `./` does not count: 202 typed, 200 stored.
        let dotted = format!("./{}", "a".repeat(MAX_PATH_LEN));
        assert_eq!(norm(&[&dotted]).unwrap(), vec![at]);
        let many: Vec<String> = (0..=MAX_PATHS).map(|i| format!("f{i}.rs")).collect();
        let err = normalize_paths(&many).unwrap_err();
        assert!(err.0.contains("at most 50"), "{err}");
        let exactly: Vec<String> = (0..MAX_PATHS).map(|i| format!("f{i}.rs")).collect();
        assert_eq!(normalize_paths(&exactly).unwrap().len(), MAX_PATHS);
        // Too many brace alternatives.
        assert!(norm(&["{a,b,c,d,e,f,g,h}/{a,b,c,d,e,f,g,h}/{a,b}"]).is_err());
    }

    #[test]
    fn error_names_the_path() {
        let err = norm(&["src/ok.rs", "/abs"]).unwrap_err();
        assert!(err.0.contains("\"/abs\""), "{err}");
        assert!(err.0.contains("relative"), "{err}");
    }

    #[test]
    fn checks_run_on_the_normalised_path() {
        // Normalising can reveal what the raw text hid: these are refused.
        for bad in [
            "./C:/x", ".//C:/x", "./../x", "a/./../b", "/abs", "\\x", "./~/x",
        ] {
            let err = norm(&[bad]).unwrap_err();
            assert!(err.0.contains(&format!("{bad:?}")), "{bad:?}: {err}");
        }
        let err = norm(&["./C:/x"]).unwrap_err();
        assert!(err.0.contains("normalised to \"C:/x\""), "{err}");
        assert!(err.0.contains("relative"), "{err}");
    }

    #[test]
    fn normalising_is_idempotent() {
        let long = format!("./{}", "a".repeat(MAX_PATH_LEN));
        let inputs = [
            "./C:/x",
            ".//a",
            "a/./b",
            "./../x",
            "dir/",
            "/abs",
            "\\x",
            "a//b/",
            "./src/**/",
            "**/",
            "./x/./",
            "c:",
            "a:b",
            long.as_str(),
        ];
        for raw in inputs {
            match normalize_one(raw) {
                // Refused raw: its normal form is refused too.
                Err(_) => assert!(
                    validate(&normalize(raw.trim())).is_err(),
                    "{raw:?} refused, yet its normal form passes"
                ),
                Ok(once) => {
                    assert_eq!(normalize(&once), once, "{raw:?}");
                    assert_eq!(
                        normalize_one(&once).as_deref(),
                        Ok(once.as_str()),
                        "{raw:?}"
                    );
                    assert!(validate(&once).is_ok(), "{raw:?}");
                }
            }
        }
    }

    #[test]
    fn overlap_edge_cases() {
        let yes = [
            ("src/store/**", "src/store/sqlite/tasks.rs"),
            ("src/store/**", "src/store/**"),
            ("src/store/**", "src/**"),
            ("src/**/*.rs", "src/store/**"),
            ("src/**/*.rs", "src/store/sqlite/tasks.rs"),
            ("tests/*.rs", "tests/ui.rs"),
            ("tests/ui.rs", "tests/ui.rs"),
            // A literal directory covers what is beneath it.
            ("src/store", "src/store/sqlite/tasks.rs"),
            ("src/store", "src/store/*.rs"),
            ("src/store/mod.rs", "src/store"),
            ("**", "anything/at/all.rs"),
            ("**/mod.rs", "src/store/mod.rs"),
            ("src/*/mod.rs", "src/store/*.rs"),
            ("src/st*", "src/*re"),
            ("{src,tests}/ui/**", "tests/ui/main.rs"),
            ("src/[ab].rs", "src/a.rs"),
            ("src/*.rs", "src/??.rs"),
        ];
        for (a, b) in yes {
            assert!(globs_overlap(a, b), "{a} should overlap {b}");
            assert!(globs_overlap(b, a), "{b} should overlap {a} (symmetric)");
        }
        let no = [
            ("tests/*.rs", "tests/ui/main.rs"),
            ("tests/*.rs", "tests/ui/**/*.rs"),
            ("src/**", "tests/**"),
            ("src/store/**", "src/service/tasks.rs"),
            ("src/a.rs", "src/b.rs"),
            ("*.rs", "*.md"),
            ("src/*.rs", "src/*.md"),
            ("docs/*.md", "src/**/*.md"),
            ("{src,tests}/ui/**", "docs/ui/x.md"),
            ("src/[ab].rs", "src/c.rs"),
        ];
        for (a, b) in no {
            assert!(!globs_overlap(a, b), "{a} should not overlap {b}");
            assert!(
                !globs_overlap(b, a),
                "{b} should not overlap {a} (symmetric)"
            );
        }
    }

    #[test]
    fn literal_prefix_and_suffix() {
        assert_eq!(literal_prefix("ab*cd"), "ab");
        assert_eq!(literal_suffix("ab*cd"), "cd");
        assert_eq!(literal_suffix("[ab].rs"), ".rs");
        assert_eq!(literal_prefix("*"), "");
        assert_eq!(literal_suffix("x*"), "");
    }

    #[test]
    fn notes() {
        assert_eq!(paths_note(&[]), "Cleared the declared paths");
        assert_eq!(
            paths_note(&["a/**".into(), "b.rs".into()]),
            "Declared paths: a/**, b.rs"
        );
    }
}
