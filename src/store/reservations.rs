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

/// One glob normalised and checked exactly as [`normalize_paths`] does each path, with only
/// the reason on failure (no `path "…":` prefix), for a caller that names the glob itself,
/// such as the Settings list editor's "High-risk line 7: …".
pub fn normalize_glob(raw: &str) -> Result<String, String> {
    let p = raw.trim();
    if p.is_empty() {
        return Err("names no path".into());
    }
    if p.chars().count() > 4 * MAX_PATH_LEN {
        return Err(format!("longer than {MAX_PATH_LEN} characters"));
    }
    let path = normalize(p);
    validate(&path)?;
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
    Wild(Wild),
}

/// A wildcard segment and its matcher, built once when the glob is compiled (building a
/// `globset` matcher compiles a regex, far dearer than a match). Equal by text.
#[derive(Debug, Clone)]
struct Wild {
    text: String,
    /// `None`: the segment does not compile, and is taken to match anything.
    matcher: Option<std::sync::Arc<globset::GlobMatcher>>,
}

impl Wild {
    fn new(text: &str) -> Self {
        Self {
            text: text.to_string(),
            matcher: GlobBuilder::new(text)
                .literal_separator(true)
                .build()
                .ok()
                .map(|g| std::sync::Arc::new(g.compile_matcher())),
        }
    }
}

impl PartialEq for Wild {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
    }
}

impl Eq for Wild {}

fn has_meta(s: &str) -> bool {
    s.contains(['*', '?', '['])
}

/// A glob's segments. A fully literal path also covers everything beneath it, like a git
/// pathspec: `src/store` reads as `src/store/**`. A segment whose only wildcards are
/// one-character classes (`[[]id]`, how `pr_file_globs` escapes a file name) is the literal
/// name it matches.
fn segments(pattern: &str) -> Vec<Seg> {
    let mut segs: Vec<Seg> = pattern
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| match s {
            "**" => Seg::Any,
            s if has_meta(s) => match unescape(s) {
                Some(lit) => Seg::Lit(lit),
                None => Seg::Wild(Wild::new(s)),
            },
            s => Seg::Lit(s.to_string()),
        })
        .collect();
    if segs.iter().all(|s| matches!(s, Seg::Lit(_))) {
        segs.push(Seg::Any);
    }
    segs
}

/// The literal name a segment matches when its only wildcards are one-character classes
/// (`[*]`, `[[]`); `None` for a real wildcard.
fn unescape(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '*' | '?' => return None,
            '[' => {
                let inner = chars.next()?;
                if matches!(inner, '!' | '^' | ']') || chars.next()? != ']' {
                    return None;
                }
                out.push(inner);
            }
            c => out.push(c),
        }
    }
    Some(out)
}

/// A glob ready to compare: its brace alternatives as segments and, when it names one literal
/// path (with what is beneath it), that path, for a plain string comparison.
struct Compiled {
    alts: Vec<Vec<Seg>>,
    literal: Option<String>,
}

fn compile(glob: &str) -> Compiled {
    let alts: Vec<Vec<Seg>> = expand(glob).iter().map(|x| segments(x)).collect();
    let literal = match alts.as_slice() {
        [one] => match one.split_last() {
            Some((Seg::Any, lits)) if !lits.is_empty() => lits
                .iter()
                .map(|s| match s {
                    Seg::Lit(l) => Some(l.as_str()),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()
                .map(|v| v.join("/")),
            _ => None,
        },
        _ => None,
    };
    Compiled { alts, literal }
}

/// Whether two compiled globs can name a common file.
fn meets(a: &Compiled, b: &Compiled) -> bool {
    if let (Some(x), Some(y)) = (&a.literal, &b.literal) {
        let under = |long: &str, short: &str| {
            long.len() > short.len()
                && long.starts_with(short)
                && long.as_bytes()[short.len()] == b'/'
        };
        return x == y || under(x, y) || under(y, x);
    }
    a.alts
        .iter()
        .any(|x| b.alts.iter().any(|y| intersect(x, y)))
}

/// Whether the one-segment glob `pattern` matches `text`; a glob that does not compile is
/// taken to match (the rule errs towards warning).
fn seg_match(pattern: &Wild, text: &str) -> bool {
    pattern.matcher.as_ref().is_none_or(|m| m.is_match(text))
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
        (Seg::Wild(wx), Seg::Wild(wy)) => {
            if seg_match(wx, &wy.text) || seg_match(wy, &wx.text) {
                return true;
            }
            let (x, y) = (wx.text.as_str(), wy.text.as_str());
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
    meets(&compile(a), &compile(b))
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
    /// For `pr`: the linked PR's number.
    pub pr: Option<i64>,
    /// The project whose files these are: for `pr`, the project of the PR's repository (a
    /// task can link a PR from another project's repository), else the task's.
    pub project_id: ProjectId,
}

/// Another live task whose reservations overlap `mine`: its globs that overlap (`theirs`), the
/// ones of `mine` they overlap, and where its overlapping globs come from: its declared paths
/// (`declared`) and/or the files of its open PR (`pr`, the number). `branch` and `open_pr` are
/// filled in by the services that advise stacking (`TaskService::add_branches`); the overlap
/// rule leaves them `None`.
#[derive(Debug, Clone, PartialEq)]
pub struct Overlap {
    pub task: Task,
    pub theirs: Vec<String>,
    pub mine: Vec<String>,
    pub declared: bool,
    pub pr: Option<i64>,
    /// The branch its work is on, to stack on: its open PR's head branch, else its recorded
    /// workspace branch; only a `stackable_branch`.
    pub branch: Option<String>,
    /// The number of its open PR, whichever files that PR changes.
    pub open_pr: Option<i64>,
    /// What both tasks' pushed branches (their changed hunks) say, filled in by
    /// `TaskService::add_regions`: `Some(SameRegion)` when they change the same code; `None`
    /// while either has no hunks, so the path overlap is all that is known. (A same-file,
    /// different-code match is dropped, not listed.)
    pub severity: Option<crate::delivery::regions::Severity>,
    /// Where both change the same code, with `severity` `SameRegion`.
    pub regions: Vec<crate::delivery::regions::SharedRegion>,
    /// With `severity` `SameRegion`: the task the pair's "Same code as task" thread note puts
    /// first (`service::region_overlap::order`, this task or the caller's) and why.
    pub first: Option<(TaskId, &'static str)>,
}

impl Overlap {
    /// The sources of the overlapping globs, as `ReservationSource` words.
    pub fn sources(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        if self.declared {
            v.push(ReservationSource::Declared.as_str());
        }
        if self.pr.is_some() {
            v.push(ReservationSource::Pr.as_str());
        }
        v
    }

    /// `severity` as a word: `same_region`, or `paths` while only the paths are known.
    pub fn severity_word(&self) -> &'static str {
        self.severity.map_or("paths", |s| s.as_str())
    }

    /// The sources in words: "declared", "in PR #12", or both.
    pub fn source_label(&self) -> String {
        match (self.declared, self.pr) {
            (true, Some(n)) => format!("declared and in PR #{n}"),
            (false, Some(n)) => format!("in PR #{n}"),
            _ => "declared".to_string(),
        }
    }
}

#[derive(Default)]
struct Hit {
    theirs: BTreeSet<String>,
    mine: BTreeSet<String>,
    declared: bool,
    pr: Option<i64>,
}

/// The live tasks, other than `task`, whose reservations in `project` overlap `mine`, in
/// `live`'s order (one entry per task, whatever the sources).
pub fn overlaps_with(
    task: TaskId,
    project: ProjectId,
    mine: &[String],
    live: &[LiveReservation],
) -> Vec<Overlap> {
    overlaps_except(project, mine, live, |t| t.id == task)
}

/// The live tasks whose reservations in `project` overlap `mine`, leaving out every task
/// `skip` picks, in `live`'s order (one entry per task, whatever the sources). The git guard
/// skips the tasks the committing session holds.
pub fn overlaps_except(
    project: ProjectId,
    mine: &[String],
    live: &[LiveReservation],
    skip: impl Fn(&Task) -> bool,
) -> Vec<Overlap> {
    let mine: Vec<(&String, Compiled)> = mine.iter().map(|m| (m, compile(m))).collect();
    let mine: Vec<(&String, &Compiled)> = mine.iter().map(|(m, c)| (*m, c)).collect();
    PreparedReservations::new(live).overlaps_in(project, &mine, 0..live.len(), skip)
}

/// Live reservations with every glob compiled once, for a render that compares many of them
/// with each other (the board's overlap counts, Needs you's PR overlap pairs): the same
/// answers as `overlaps_with`, without compiling each glob again for every comparison.
pub struct PreparedReservations<'a> {
    live: &'a [LiveReservation],
    compiled: Vec<Vec<(&'a String, Compiled)>>,
}

impl<'a> PreparedReservations<'a> {
    pub fn new(live: &'a [LiveReservation]) -> Self {
        let compiled = live
            .iter()
            .map(|r| r.paths.iter().map(|p| (p, compile(p))).collect())
            .collect();
        Self { live, compiled }
    }

    /// `overlaps_with(task, project, paths_of(task), live)` for each live task: how many
    /// other live tasks its reservations overlap.
    pub fn overlap_counts(&self) -> std::collections::HashMap<TaskId, usize> {
        let mut counts = std::collections::HashMap::new();
        for r in self.live {
            if counts.contains_key(&r.task.id) {
                continue;
            }
            // `paths_of`: every glob of the task, each once with the project it is in.
            let mut seen = BTreeSet::new();
            let mine: Vec<(ProjectId, &Compiled)> = self
                .live
                .iter()
                .zip(&self.compiled)
                .filter(|(o, _)| o.task.id == r.task.id)
                .flat_map(|(o, c)| c.iter().map(move |pc| (o.project_id, pc)))
                .filter(|(project, (p, _))| seen.insert((*project, *p)))
                .map(|(project, (_, c))| (project, c))
                .collect();
            let mut hit: BTreeSet<TaskId> = BTreeSet::new();
            for (o, theirs) in self.live.iter().zip(&self.compiled) {
                if o.task.id == r.task.id || hit.contains(&o.task.id) {
                    continue;
                }
                if theirs.iter().any(|(_, t)| {
                    mine.iter()
                        .any(|(project, m)| *project == o.project_id && meets(t, m))
                }) {
                    hit.insert(o.task.id);
                }
            }
            counts.insert(r.task.id, hit.len());
        }
        counts
    }

    /// `overlaps_with(live[i].task.id, live[i].project_id, &live[i].paths, &live[j..=j])`:
    /// whether entry `i`'s globs overlap entry `j`'s, as that would answer.
    pub fn overlap_between(&self, i: usize, j: usize) -> Option<Overlap> {
        let r = &self.live[i];
        let mine: Vec<(&String, &Compiled)> =
            self.compiled[i].iter().map(|(p, c)| (*p, c)).collect();
        self.overlaps_in(r.project_id, &mine, j..j + 1, |t| t.id == r.task.id)
            .pop()
    }

    fn overlaps_in(
        &self,
        project: ProjectId,
        compiled: &[(&String, &Compiled)],
        entries: std::ops::Range<usize>,
        skip: impl Fn(&Task) -> bool,
    ) -> Vec<Overlap> {
        let mut order = Vec::new();
        let mut by_task: BTreeMap<TaskId, Hit> = BTreeMap::new();
        for k in entries {
            let r = &self.live[k];
            if r.project_id != project || skip(&r.task) {
                continue;
            }
            for (theirs, t) in &self.compiled[k] {
                for (m, c) in compiled {
                    if meets(t, c) {
                        let e = by_task.entry(r.task.id).or_insert_with(|| {
                            order.push(r.task.clone());
                            Hit::default()
                        });
                        e.theirs.insert((*theirs).clone());
                        e.mine.insert((*m).clone());
                        match r.source {
                            ReservationSource::Declared => e.declared = true,
                            // `pr` rows exist only for a PR with a number.
                            ReservationSource::Pr => e.pr = e.pr.or(r.pr),
                        }
                    }
                }
            }
        }
        order
            .into_iter()
            .map(|t| {
                let hit = by_task.remove(&t.id).unwrap_or_default();
                Overlap {
                    task: t,
                    theirs: hit.theirs.into_iter().collect(),
                    mine: hit.mine.into_iter().collect(),
                    declared: hit.declared,
                    pr: hit.pr,
                    branch: None,
                    open_pr: None,
                    severity: None,
                    regions: Vec::new(),
                    first: None,
                }
            })
            .collect()
    }
}

/// Branch names never offered as a base to stack on: a default branch is where stacked work
/// lands, not a task's own work.
const TRUNKS: &[&str] = &["main", "master", "trunk", "develop", "HEAD"];

/// Whether `b` may be named in stacking advice: a task branch (not a default branch) of at
/// most 255 ASCII letters, digits and `/ . _ - + @ # = , %`, shaped like a git branch name.
/// The name is peer-written (a workspace report or a PR's head), so anything else is left out
/// rather than quoted into advice.
pub fn stackable_branch(b: &str) -> bool {
    !b.is_empty()
        && b.len() <= 255
        && !TRUNKS.contains(&b)
        && b.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+@#=,%".contains(c))
        && !b.starts_with(['-', '/', '.'])
        && !b.ends_with(['/', '.'])
        && !b.contains("..")
        && !b.contains("//")
        && !b.ends_with(".lock")
}

/// One overlapping task, as stacking advice sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StackCandidate<'a> {
    pub short_id: &'a str,
    pub branch: Option<&'a str>,
    pub open_pr: Option<i64>,
}

/// The stacking advice for a set of overlapping tasks, or `None` when none of them has a
/// branch to stack on (the caller then advises coordinating or waiting). The base is the
/// newest open PR (the highest number) among the overlaps with a branch, else the first
/// overlap with a branch; the others with a branch are listed. One paragraph, shared by the
/// `task_claim` / `task_update` note and the `axl guard` warning.
pub fn stack_advice(candidates: &[StackCandidate<'_>]) -> Option<String> {
    let mut with: Vec<(StackCandidate<'_>, &str)> = candidates
        .iter()
        .filter_map(|c| c.branch.filter(|b| stackable_branch(b)).map(|b| (*c, b)))
        .collect();
    // The first of the highest PR numbers; an open PR beats none.
    let mut at = None;
    for (i, (c, _)) in with.iter().enumerate() {
        if at.is_none_or(|j: usize| c.open_pr > with[j].0.open_pr) {
            at = Some(i);
        }
    }
    let (base, branch) = with.remove(at?);
    let what = |c: &StackCandidate<'_>| match c.open_pr {
        Some(n) => format!("{}, PR #{n}", c.short_id),
        None => format!("{}, no PR yet", c.short_id),
    };
    let mut s = format!(
        "Stack on it rather than wait: start your branch from `{branch}` ({}) and open your \
         PR with base `{branch}`. Axle registers the GitHub stack when \
         `delivery.register_stacks` is on and no PR in the chain is a draft or shares a base \
         with another; otherwise run `gh stack init --base main <branches…> && gh stack \
         submit` yourself. After theirs merges, run `gh stack rebase --upstack` on your \
         branch and push only your branch with `git push --force-with-lease` (or \
         `git rebase --onto origin/main {}` before a fetch prunes \
         `origin/{branch}`).",
        what(&base),
        crate::delivery::engine::restack::shell_word(&format!("origin/{branch}"))
    );
    if base.open_pr.is_none() {
        s.push_str(&format!(
            " If `origin/{branch}` does not exist yet, ask its holder to push it (task_post)."
        ));
    }
    if !with.is_empty() {
        let others: Vec<String> = with
            .iter()
            .map(|(c, b)| format!("`{b}` ({})", what(c)))
            .collect();
        s.push_str(&format!(" Also overlapping: {}.", others.join(", ")));
    }
    s.push_str(" Never merge their PR yourself; reservations warn, they never block.");
    Some(s)
}

/// The paths of `task`'s reservations of `source` in `live`, sorted, with the PR number for
/// `pr`.
pub fn source_paths(
    task: TaskId,
    source: ReservationSource,
    live: &[LiveReservation],
) -> (Vec<String>, Option<i64>) {
    let mut paths = Vec::new();
    let mut pr = None;
    for r in live
        .iter()
        .filter(|r| r.task.id == task && r.source == source)
    {
        paths.extend(r.paths.iter().cloned());
        pr = pr.or(r.pr);
    }
    paths.sort();
    paths.dedup();
    (paths, pr)
}

/// Most files of one PR kept as reservations; the rest are left out and the cut is recorded.
pub const MAX_PR_FILES: usize = 300;

/// Most staged files one git guard check (`POST /v1/reservations/check`) looks at.
pub const MAX_CHECK_FILES: usize = 1000;

/// A PR's changed file names as literal globs (see the spec's step 2, decision 3): `*`, `?`
/// and `[` escaped as one-character classes, whitespace read as `?`. Names with a brace or a
/// control character, and names that still fail validation, are skipped and counted. Sorted,
/// duplicates collapsed.
pub fn pr_file_globs(files: &[String]) -> (Vec<String>, usize) {
    let mut out = BTreeSet::new();
    let mut skipped = 0;
    for f in files {
        if f.contains(['{', '}']) || f.chars().any(char::is_control) {
            skipped += 1;
            continue;
        }
        let mut g = String::with_capacity(f.len());
        for c in f.chars() {
            match c {
                '*' => g.push_str("[*]"),
                '?' => g.push_str("[?]"),
                '[' => g.push_str("[[]"),
                c if c.is_whitespace() => g.push('?'),
                c => g.push(c),
            }
        }
        match normalize_one(&g) {
            Ok(p) => {
                out.insert(p);
            }
            Err(_) => skipped += 1,
        }
    }
    (out.into_iter().collect(), skipped)
}

/// A PR's changed files as the task's `pr` reservations (see `Store::record_pr_paths`).
#[derive(Debug, Clone)]
pub struct PrPathsWrite {
    pub task: TaskId,
    /// The linked PR's repository (`owner/name`) and number: the write replaces, or clears,
    /// that PR's reservations only.
    pub repo: String,
    pub number: i64,
    /// The head commit the files were read at; `None` clears the reservations (the PR was
    /// merged or closed).
    pub head_sha: Option<String>,
    /// Through `pr_file_globs`.
    pub paths: Vec<String>,
    /// The list was cut at `MAX_PR_FILES`.
    pub truncated: bool,
    /// The list is the forge's own file list for this head (renames with their old path),
    /// not a stand-in such as a query's first page. A listed write at the head an unlisted
    /// one was recorded at records its event even when the set is the same, so the event
    /// says the full list was applied.
    pub listed: bool,
    /// File names `pr_file_globs` skipped.
    pub skipped: usize,
    /// Notes to the human about other open PRs these files overlap; inserted only when the
    /// write records its event (a new head or a new set).
    pub notes: Vec<crate::domain::Message>,
    pub now: OffsetDateTime,
}

/// What `record_pr_paths` did.
#[derive(Debug, Clone, PartialEq)]
pub struct PrPathsRecorded {
    pub task: Task,
    pub paths: Vec<String>,
    /// The head or the set changed, or a listed write followed an unlisted one at the same
    /// head: rows replaced, a `pr_paths` event recorded, the notes inserted.
    pub changed: bool,
}

/// The `pr_paths` event's payload.
pub fn pr_paths_payload(w: &PrPathsWrite) -> serde_json::Value {
    serde_json::json!({
        "repo": w.repo,
        "number": w.number,
        "head_sha": w.head_sha,
        "count": w.paths.len(),
        "truncated": w.truncated,
        "skipped": w.skipped,
        "listed": w.listed,
    })
}

/// The `pr_paths` event's note.
pub fn pr_paths_note(w: &PrPathsWrite) -> String {
    let n = w.number;
    match &w.head_sha {
        None => format!("PR #{n} is no longer open: its file reservations ended"),
        Some(_) => {
            let count = w.paths.len();
            let files = if count == 1 { "file" } else { "files" };
            let mut note = format!("PR #{n} changes {count} {files}");
            if w.truncated {
                note.push_str(&format!(" (the first {MAX_PR_FILES} are reserved)"));
            }
            if w.skipped > 0 {
                note.push_str(&format!("; {} file names skipped", w.skipped));
            }
            note
        }
    }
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

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn pr_files_become_literal_globs() {
        let (globs, skipped) = pr_file_globs(&names(&[
            "src/lib.rs",
            "app/[id]/page.tsx",
            "app/[[...slug]]/page.tsx",
            "docs/what is this?.md",
            "weird*name.txt",
            "src/lib.rs",
            "a/{b,c}.rs",
            "bad\u{7}.rs",
            &"x".repeat(MAX_PATH_LEN + 1),
        ]));
        assert_eq!(
            globs,
            vec![
                "app/[[][[]...slug]]/page.tsx",
                "app/[[]id]/page.tsx",
                "docs/what?is?this[?].md",
                "src/lib.rs",
                "weird[*]name.txt",
            ]
        );
        assert_eq!(skipped, 3);
        // Each is a valid stored glob, matching exactly its file.
        for g in &globs {
            assert_eq!(normalize_one(g).as_deref(), Ok(g.as_str()));
        }
        let m = GlobBuilder::new("app/[[]id]/page.tsx")
            .literal_separator(true)
            .build()
            .unwrap()
            .compile_matcher();
        assert!(m.is_match("app/[id]/page.tsx"));
        assert!(!m.is_match("app/i/page.tsx"));
    }

    #[test]
    fn escaped_names_overlap_as_literals() {
        // Two different bracketed directories do not overlap; the same one does.
        assert!(!globs_overlap(
            "app/[[]id]/page.tsx",
            "app/[[]slug]/page.tsx"
        ));
        assert!(globs_overlap("app/[[]id]/page.tsx", "app/[[]id]/page.tsx"));
        // A declared wildcard still meets an escaped name.
        assert!(globs_overlap("app/*/page.tsx", "app/[[]id]/page.tsx"));
        assert!(globs_overlap("app/**", "app/[[]id]/page.tsx"));
        // A declared class is a wildcard, not an escape.
        assert!(globs_overlap("app/[ab].rs", "app/a.rs"));
        assert!(!globs_overlap("weird[*]name.txt", "weirdXname.txt"));
        assert!(globs_overlap("weird*name.txt", "weird[*]name.txt"));
        // Literal paths: equal, or one beneath the other; a shared prefix is not enough.
        assert!(globs_overlap("src/store", "src/store/mod.rs"));
        assert!(!globs_overlap("src/store", "src/storex/mod.rs"));
        assert!(globs_overlap("src/store/**", "src/store"));
    }

    #[test]
    fn pr_notes() {
        let w = |sha: Option<&str>, n: usize, truncated: bool, skipped: usize| PrPathsWrite {
            task: TaskId::new(),
            repo: "acme/web".into(),
            number: 7,
            head_sha: sha.map(str::to_string),
            paths: (0..n).map(|i| format!("f{i}")).collect(),
            truncated,
            skipped,
            listed: true,
            notes: Vec::new(),
            now: OffsetDateTime::UNIX_EPOCH,
        };
        assert_eq!(
            pr_paths_note(&w(Some("a"), 1, false, 0)),
            "PR #7 changes 1 file"
        );
        assert_eq!(
            pr_paths_note(&w(Some("a"), 300, true, 2)),
            "PR #7 changes 300 files (the first 300 are reserved); 2 file names skipped"
        );
        assert_eq!(
            pr_paths_note(&w(None, 0, false, 0)),
            "PR #7 is no longer open: its file reservations ended"
        );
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

    fn cand<'a>(id: &'a str, branch: Option<&'a str>, pr: Option<i64>) -> StackCandidate<'a> {
        StackCandidate {
            short_id: id,
            branch,
            open_pr: pr,
        }
    }

    #[test]
    fn stackable_branches() {
        for ok in ["feat/axl-1234abcd-x", "fix/a.b", "user@x/y"] {
            assert!(stackable_branch(ok), "{ok}");
        }
        for bad in [
            "", "main", "master", "HEAD", "-x", "a..b", "a b", "a`b", "a/", "x.lock", "a\nb",
        ] {
            assert!(!stackable_branch(bad), "{bad:?}");
        }
    }

    #[test]
    fn stack_advice_needs_a_branch() {
        assert_eq!(stack_advice(&[]), None);
        assert_eq!(stack_advice(&[cand("axl-1", None, Some(3))]), None);
        assert_eq!(stack_advice(&[cand("axl-1", Some("main"), None)]), None);
    }

    #[test]
    fn stack_advice_names_the_branch() {
        let s = stack_advice(&[cand("axl-1", Some("feat/one"), Some(7))]).unwrap();
        assert!(
            s.contains("start your branch from `feat/one` (axl-1, PR #7)"),
            "{s}"
        );
        assert!(s.contains("Axle registers the GitHub stack when"), "{s}");
        assert!(s.contains("gh stack submit` yourself"), "{s}");
        assert!(!s.contains("git switch"), "{s}");
        assert!(s.contains("base `feat/one`"), "{s}");
        assert!(s.contains("gh stack rebase"), "{s}");
        assert!(
            s.contains("git rebase --onto origin/main origin/feat/one` before a fetch prunes"),
            "{s}"
        );
        assert!(s.contains("Never merge"), "{s}");
        assert!(!s.contains("push it"), "{s}");
        assert!(!s.contains("Also overlapping"), "{s}");
    }

    #[test]
    fn stack_advice_picks_the_newest_pr_and_lists_the_rest() {
        let s = stack_advice(&[
            cand("axl-1", Some("feat/old"), Some(7)),
            cand("axl-2", Some("feat/ws"), None),
            cand("axl-3", Some("feat/new"), Some(12)),
            cand("axl-4", None, None),
        ])
        .unwrap();
        assert!(s.contains("from `feat/new` (axl-3, PR #12)"), "{s}");
        assert!(
            s.contains(
                "Also overlapping: `feat/old` (axl-1, PR #7), `feat/ws` (axl-2, no PR yet)."
            ),
            "{s}"
        );
        assert!(!s.contains("axl-4"), "{s}");
    }

    #[test]
    fn stack_advice_on_a_workspace_branch_asks_for_a_push() {
        let s = stack_advice(&[cand("axl-2", Some("feat/ws"), None)]).unwrap();
        assert!(s.contains("from `feat/ws` (axl-2, no PR yet)"), "{s}");
        assert!(s.contains("ask its holder to push it"), "{s}");
    }
}
