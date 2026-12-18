//! A branch's changed hunks (fewer rebases, step 1): which lines of which files a branch
//! changes, as line ranges against the merge base with the default branch, so two branches
//! that touch the same lines can be told apart from two that only touch the same files.
//!
//! Two sources feed it, both pure here:
//! - the push hook runs `git diff --unified=0 <merge-base> <head>` and hands the output to
//!   `parse_diff`, then widens each range with the file's content at the merge base
//!   (`widen`);
//! - the delivery engine reads the forge's per-file patches (`patch_ranges`) for a linked
//!   PR, where no file content is at hand, so every range is widened by `PAD` lines.
//!
//! Ranges are base-side (the merge base's line numbers), 1-based and inclusive, so ranges of
//! two branches off the same known base compare directly. A set without a known base must
//! not be compared with another set: GitHub's PR patches do not expose their merge base.
//! A pure insertion after base line `n`
//! touches `n..=n+1` (`n` is 0 at the top of the file: `1..=1`). An added file has no
//! base-side lines (empty `ranges`, status `added`); a deleted file covers every base line.
//! Binary files are left out: their lines are unknown.
//!
//! Widening: a Rust file's range grows to the innermost enclosing `fn` or `impl` block (its
//! doc comments and attributes included), found by a brace scan that skips strings, chars
//! and comments; an end no block encloses, and every other file, grows by `PAD` lines.
//! Widened ranges are clamped to the file (when its length is known) and merged.

use serde::{Deserialize, Serialize};

/// Lines a range grows by on each side when no enclosing block is known.
pub const PAD: u32 = 5;
/// At most this many files are kept in one set; the rest is cut (`HunkSet::truncated`).
pub const MAX_FILES: usize = 300;
/// At most this many ranges per file; past it, the last kept range spans the rest.
pub const MAX_RANGES: usize = 64;
/// At most this many bytes of serialized files in one set; files past it are cut.
pub const MAX_BYTES: usize = 64 * 1024;
/// Paths longer than this are left out (no real path is).
pub const MAX_PATH: usize = 1024;

/// One changed file: its path on the branch, the path it had at the base for a rename,
/// what happened to it, and the base-side line ranges it changes (widened).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileHunks {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    /// `modified`, `added`, `deleted` or `renamed`.
    pub status: String,
    /// `[start, end]`, 1-based and inclusive, against the base; sorted and disjoint.
    #[serde(default)]
    pub ranges: Vec<[u32; 2]>,
}

/// A branch's changed hunks at one head.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HunkSet {
    /// The merge base the ranges are against, when known (the hook's; a PR's patch is
    /// against its own merge base, which the forge does not name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    pub files: Vec<FileHunks>,
    /// Files were left out (`MAX_FILES`, `MAX_BYTES`, or a file list cut by the forge).
    #[serde(default)]
    pub truncated: bool,
}

/// One file of a `git diff`, before widening.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffFile {
    pub path: String,
    pub old_path: Option<String>,
    pub status: &'static str,
    pub binary: bool,
    /// Base-side ranges, unwidened, sorted and merged.
    pub ranges: Vec<(u32, u32)>,
}

/// The files of a `git diff --unified=0` (any context size works) with base-side ranges.
/// Renames (`-M`) keep the new path in `path` and the base one in `old_path`. Unreadable
/// sections are skipped; nothing here fails.
pub fn parse_diff(diff: &str) -> Vec<DiffFile> {
    let mut out = Vec::new();
    let mut lines = diff.lines().peekable();
    while let Some(line) = lines.next() {
        let Some(header) = line.strip_prefix("diff --git ") else {
            continue;
        };
        let (mut a, mut b) = split_git_header(header).unwrap_or_default();
        let mut status = "modified";
        let mut binary = false;
        let mut patch = String::new();
        while let Some(&next) = lines.peek() {
            if next.starts_with("diff --git ") {
                break;
            }
            lines.next();
            if next.starts_with("@@") {
                patch.push_str(next);
                patch.push('\n');
                // The hunk body: every line up to the next header.
                while let Some(&body) = lines.peek() {
                    if body.starts_with("diff --git ") || body.starts_with("@@") {
                        break;
                    }
                    lines.next();
                    patch.push_str(body);
                    patch.push('\n');
                }
            } else if next.starts_with("new file mode") {
                status = "added";
            } else if next.starts_with("deleted file mode") {
                status = "deleted";
            } else if let Some(from) = next.strip_prefix("rename from ") {
                status = "renamed";
                a = unquote(from);
            } else if let Some(to) = next.strip_prefix("rename to ") {
                status = "renamed";
                b = unquote(to);
            } else if next.starts_with("Binary files ") || next == "GIT binary patch" {
                binary = true;
            } else if let Some(p) = next.strip_prefix("--- ") {
                if p != "/dev/null" {
                    a = strip_side(&unquote(p), "a/");
                }
            } else if let Some(p) = next.strip_prefix("+++ ")
                && p != "/dev/null"
            {
                b = strip_side(&unquote(p), "b/");
            }
        }
        if b.is_empty() {
            b = a.clone();
        }
        if b.is_empty() || b.len() > MAX_PATH {
            continue;
        }
        let ranges = match status {
            "added" => Vec::new(),
            _ => patch_ranges(&patch),
        };
        out.push(DiffFile {
            old_path: (status == "renamed" && a != b && !a.is_empty()).then_some(a),
            path: b,
            status,
            binary,
            ranges,
        });
    }
    out
}

/// The `a/x b/y` of a `diff --git` line, prefixes removed. Quoted paths are unquoted; an
/// unquoted pair is split in the middle when both halves name the same path (the only
/// case a path with spaces is ambiguous), else at the last ` b/`.
fn split_git_header(h: &str) -> Option<(String, String)> {
    if h.starts_with('"') {
        let end = closing_quote(h)?;
        let a = unquote(h.get(..=end)?);
        let b = unquote(h.get(end + 1..)?.trim_start());
        return Some((strip_side(&a, "a/"), strip_side(&b, "b/")));
    }
    // Only a space (one byte) in the middle splits there, so both slices are whole.
    let half = h.len() / 2;
    if h.len() % 2 == 1
        && h.as_bytes().get(half) == Some(&b' ')
        && let (Some(a), Some(b)) = (h.get(..half), h.get(half + 1..))
        && a.starts_with("a/")
        && a.get(2..) == b.get(2..)
    {
        return Some((strip_side(a, "a/"), strip_side(b, "b/")));
    }
    let at = h.rfind(" b/")?;
    Some((
        strip_side(h.get(..at)?, "a/"),
        strip_side(h.get(at + 1..)?, "b/"),
    ))
}

fn closing_quote(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Some(i),
            _ => i += 1,
        }
    }
    None
}

fn strip_side(p: &str, side: &str) -> String {
    p.strip_prefix(side).unwrap_or(p).to_string()
}

/// A path as git prints it: a C-quoted one (`"a/\303\251 x"`) unquoted, else as is. A
/// trailing tab (git adds one after a path with spaces in `---`/`+++`) is dropped.
fn unquote(p: &str) -> String {
    let p = p.strip_suffix('\t').unwrap_or(p);
    let Some(inner) = p.strip_prefix('"').and_then(|q| q.strip_suffix('"')) else {
        return p.to_string();
    };
    let mut bytes = Vec::with_capacity(inner.len());
    let mut it = inner.bytes().peekable();
    while let Some(c) = it.next() {
        if c != b'\\' {
            bytes.push(c);
            continue;
        }
        match it.next() {
            Some(b'n') => bytes.push(b'\n'),
            Some(b't') => bytes.push(b'\t'),
            Some(b'"') => bytes.push(b'"'),
            Some(b'\\') => bytes.push(b'\\'),
            Some(d @ b'0'..=b'7') => {
                let mut v = u32::from(d - b'0');
                for _ in 0..2 {
                    if let Some(&n @ b'0'..=b'7') = it.peek() {
                        v = v * 8 + u32::from(n - b'0');
                        it.next();
                    }
                }
                bytes.push(v as u8);
            }
            Some(o) => bytes.push(o),
            None => {}
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The base-side ranges one file's patch changes (`@@` hunks with their bodies, any context
/// size: context lines only move the position). A removed line touches itself; an added
/// line touches the base lines on either side of where it goes. Sorted and merged.
pub fn patch_ranges(patch: &str) -> Vec<(u32, u32)> {
    let mut ranges = Vec::new();
    let mut old: Option<u32> = None;
    // The added lines follow removed ones: they replace them, and touch nothing more.
    let mut replacing = false;
    for line in patch.lines() {
        if line.starts_with("@@") {
            old = hunk_old_start(line);
            replacing = false;
            continue;
        }
        let Some(at) = old.as_mut() else { continue };
        match line.as_bytes().first() {
            Some(b' ') => {
                *at = at.saturating_add(1);
                replacing = false;
            }
            Some(b'-') => {
                ranges.push((*at, *at));
                *at = at.saturating_add(1);
                replacing = true;
            }
            // A pure insertion goes between base lines `at - 1` and `at`.
            Some(b'+') if !replacing => {
                ranges.push((at.saturating_sub(1).max(1), (*at).max(1)));
            }
            _ => {}
        }
    }
    merge(ranges, 0)
}

/// The new-side line ranges changed by a file patch. Ranges are 1-based and inclusive;
/// removed-only hunks have no new-side lines and therefore produce no range.
pub fn patch_new_ranges(patch: &str) -> Vec<(u32, u32)> {
    let mut ranges = Vec::new();
    let mut new: Option<u32> = None;
    for line in patch.lines() {
        if line.starts_with("@@") {
            new = hunk_new_start(line);
            continue;
        }
        let Some(at) = new.as_mut() else { continue };
        match line.as_bytes().first() {
            Some(b' ') => *at = at.saturating_add(1),
            Some(b'+') => {
                ranges.push((*at, *at));
                *at = at.saturating_add(1);
            }
            Some(b'-') | Some(b'\\') => {}
            _ => {}
        }
    }
    merge(ranges, 0)
}

/// Parse new-side line ranges from a whole unified patch, keyed by the path after merge.
pub fn new_ranges_by_file(diff: &str) -> Vec<(String, Vec<(u32, u32)>)> {
    let mut out = Vec::new();
    let mut path: Option<String> = None;
    let mut patch = String::new();
    let flush = |out: &mut Vec<(String, Vec<(u32, u32)>)>,
                 path: &mut Option<String>,
                 patch: &mut String| {
        if let Some(path) = path.take() {
            let ranges = patch_new_ranges(patch);
            if path.len() <= MAX_PATH {
                out.push((path, ranges));
            }
        }
        patch.clear();
    };
    for line in diff.lines() {
        if let Some(header) = line.strip_prefix("diff --git ") {
            flush(&mut out, &mut path, &mut patch);
            path = split_git_header(header).map(|(_, b)| b);
        } else if let Some(p) = line.strip_prefix("+++ b/") {
            if p.len() <= MAX_PATH {
                path = Some(unquote(p));
            }
        } else if line.starts_with("+++ /dev/null") {
            path = None;
        }
        patch.push_str(line);
        patch.push('\n');
    }
    flush(&mut out, &mut path, &mut patch);
    out
}

fn hunk_new_start(h: &str) -> Option<u32> {
    let new = h.split_once(" +")?.1.split_whitespace().next()?;
    let (start, _) = match new.split_once(',') {
        Some((s, l)) => (s.parse::<u32>().ok()?, l.parse::<u32>().ok()?),
        None => (new.parse::<u32>().ok()?, 1),
    };
    Some(start)
}

/// The first base line a hunk header's body starts at (`@@ -a,b +c,d @@`): `a`, or `a + 1`
/// when the hunk removes nothing (`b` is 0: `a` is the line it inserts after).
fn hunk_old_start(h: &str) -> Option<u32> {
    let old = h.strip_prefix("@@ -")?.split_whitespace().next()?;
    let (start, len) = match old.split_once(',') {
        Some((s, l)) => (s.parse::<u32>().ok()?, l.parse::<u32>().ok()?),
        None => (old.parse::<u32>().ok()?, 1),
    };
    Some(if len == 0 {
        start.saturating_add(1)
    } else {
        start
    })
}

/// Sorts `ranges` and merges any that overlap or lie within `gap` lines of each other.
fn merge(mut ranges: Vec<(u32, u32)>, gap: u32) -> Vec<(u32, u32)> {
    ranges.sort_unstable();
    let mut out: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
    for (s, e) in ranges {
        match out.last_mut() {
            Some(last) if s <= last.1.saturating_add(gap).saturating_add(1) => {
                last.1 = last.1.max(e);
            }
            _ => out.push((s, e)),
        }
    }
    out
}

/// Whether `path` is a Rust source file, whose ranges widen to their `fn` / `impl` block.
pub fn is_rust(path: &str) -> bool {
    path.ends_with(".rs")
}

/// `ranges` widened (see the module docs): `content` is the file at the base, `None` when
/// it is not at hand (every range then grows by `PAD`, clamped only at line 1).
pub fn widen(path: &str, ranges: &[(u32, u32)], content: Option<&str>) -> Vec<(u32, u32)> {
    let lines = content.map(|c| u32::try_from(c.lines().count()).unwrap_or(u32::MAX));
    let blocks = match content {
        Some(c) if is_rust(path) => rust_blocks(c),
        _ => Vec::new(),
    };
    // The innermost block holding line `n`: the shortest one.
    let inner = |n: u32| {
        blocks
            .iter()
            .filter(|(s, e)| *s <= n && n <= *e)
            .min_by_key(|(s, e)| e.saturating_sub(*s))
            .copied()
    };
    let widened = ranges
        .iter()
        .map(|&(s, e)| {
            let start = inner(s).map_or(s.saturating_sub(PAD), |b| b.0).max(1);
            let mut end = inner(e).map_or(e.saturating_add(PAD), |b| b.1);
            if let Some(n) = lines {
                end = end.min(n.max(1));
            }
            (start.min(end), end)
        })
        .collect();
    merge(widened, 0)
}

/// The `fn` and `impl` blocks of Rust source `src`, as 1-based inclusive line spans: from
/// the item's first doc comment or attribute line to its closing brace. A brace scan, not a
/// parser: strings (raw ones too), char literals and comments are skipped, and a keyword's
/// block is the first `{` after it unless a `;` ends the item first (a declaration).
pub fn rust_blocks(src: &str) -> Vec<(u32, u32)> {
    let text: Vec<char> = src.chars().collect();
    let mut blocks = Vec::new();
    // Open braces: the item start line when the brace opens a `fn` / `impl` body.
    let mut stack: Vec<Option<u32>> = Vec::new();
    // A `fn` / `impl` keyword whose body brace has not opened yet: its line and depth.
    let mut pending: Option<(u32, usize)> = None;
    let mut line: u32 = 1;
    let mut i = 0;
    let n = text.len();
    while i < n {
        let c = text[i];
        match c {
            '\n' => {
                line = line.saturating_add(1);
                i += 1;
            }
            '/' if text.get(i + 1) == Some(&'/') => {
                while i < n && text[i] != '\n' {
                    i += 1;
                }
            }
            '/' if text.get(i + 1) == Some(&'*') => {
                let mut depth = 0;
                while i < n {
                    if text[i] == '/' && text.get(i + 1) == Some(&'*') {
                        depth += 1;
                        i += 2;
                    } else if text[i] == '*' && text.get(i + 1) == Some(&'/') {
                        depth -= 1;
                        i += 2;
                        if depth == 0 {
                            break;
                        }
                    } else {
                        if text[i] == '\n' {
                            line = line.saturating_add(1);
                        }
                        i += 1;
                    }
                }
            }
            '"' => {
                i += 1;
                while i < n && text[i] != '"' {
                    if text[i] == '\\' {
                        i += 1;
                    }
                    if i < n && text[i] == '\n' {
                        line = line.saturating_add(1);
                    }
                    i += 1;
                }
                i += 1;
            }
            '\'' => {
                // A char literal (`'x'`, `'\n'`, `'\u{1F600}'`), else a lifetime or label.
                if text.get(i + 1) == Some(&'\\') {
                    // Past the quote, the backslash and the escaped character.
                    i += 3;
                    while i < n && text[i] != '\'' && text[i] != '\n' {
                        i += 1;
                    }
                    i += 1;
                } else if text.get(i + 2) == Some(&'\'') {
                    i += 3;
                } else {
                    i += 1;
                }
            }
            '{' => {
                let opens = pending
                    .filter(|&(_, depth)| depth == stack.len())
                    .map(|(at, _)| at);
                if opens.is_some() {
                    pending = None;
                }
                stack.push(opens);
                i += 1;
            }
            '}' => {
                if let Some(Some(start)) = stack.pop() {
                    blocks.push((start, line));
                }
                // An item whose keyword sat inside the closed braces never opened here.
                if pending.is_some_and(|(_, depth)| depth > stack.len()) {
                    pending = None;
                }
                i += 1;
            }
            ';' => {
                if pending.is_some_and(|(_, depth)| depth == stack.len()) {
                    pending = None;
                }
                i += 1;
            }
            c if c.is_alphabetic() || c == '_' => {
                let start = i;
                while i < n && (text[i].is_alphanumeric() || text[i] == '_') {
                    i += 1;
                }
                let word: String = text[start..i].iter().collect();
                // A raw string (`r"…"`, `r#"…"#`, `br"…"`, `cr#"…"#`): skipped whole.
                if matches!(word.as_str(), "r" | "br" | "cr")
                    && let Some(hashes) = raw_string_hashes(&text, i)
                {
                    // Past the hashes and the opening quote.
                    i += hashes + 1;
                    while i < n {
                        if text[i] == '"' && (1..=hashes).all(|k| text.get(i + k) == Some(&'#')) {
                            i += 1 + hashes;
                            break;
                        }
                        if text[i] == '\n' {
                            line = line.saturating_add(1);
                        }
                        i += 1;
                    }
                    continue;
                }
                // `fn f() -> impl Trait {`: the `fn` already waits for that brace.
                if (word == "fn" || word == "impl") && pending.is_none() {
                    pending = Some((line, stack.len()));
                }
            }
            _ => i += 1,
        }
    }
    // Each block starts at its doc comments and attributes.
    let src_lines: Vec<&str> = src.lines().collect();
    blocks
        .into_iter()
        .map(|(start, end)| {
            let mut s = start;
            while s > 1 {
                let above = src_lines
                    .get(s as usize - 2)
                    .map(|l| l.trim_start())
                    .unwrap_or("");
                if above.starts_with("///") || above.starts_with("#[") || above.starts_with("//!") {
                    s -= 1;
                } else {
                    break;
                }
            }
            (s, end)
        })
        .collect()
}

/// The number of `#` of a raw string whose prefix (`r`, `br`, `cr`) ends just before `i`,
/// or `None` when no hashes and quote follow there (a raw identifier, `r#match`, or a
/// plain identifier).
fn raw_string_hashes(text: &[char], i: usize) -> Option<usize> {
    let mut k = i;
    while text.get(k) == Some(&'#') {
        k += 1;
    }
    (text.get(k) == Some(&'"')).then_some(k - i)
}

/// Builds a set from parsed files, widening each with the content `content_of` gives for
/// its base path (`None`: not at hand), and caps it (`cap`). Binary files are left out.
pub fn build(
    base: Option<String>,
    files: Vec<DiffFile>,
    mut content_of: impl FnMut(&DiffFile) -> Option<String>,
    truncated: bool,
) -> HunkSet {
    let files = files
        .into_iter()
        .filter(|f| !f.binary)
        .map(|f| {
            let ranges = match f.status {
                "added" => Vec::new(),
                _ => {
                    let content = content_of(&f);
                    widen(&f.path, &f.ranges, content.as_deref())
                }
            };
            FileHunks {
                path: f.path,
                old_path: f.old_path,
                status: f.status.to_string(),
                ranges: ranges.into_iter().map(|(s, e)| [s, e]).collect(),
            }
        })
        .collect();
    cap(HunkSet {
        base,
        files,
        truncated,
    })
}

/// One PR file as the forge lists it, for `from_patches`.
#[derive(Debug, Clone, Copy)]
pub struct PatchFile<'a> {
    pub filename: &'a str,
    pub previous_filename: Option<&'a str>,
    /// The forge's status (`added`, `removed`, `modified`, `renamed`, `copied`, `changed`).
    pub status: Option<&'a str>,
    /// The file's patch; `None` for a binary file, or one too large for the forge to show.
    pub patch: Option<&'a str>,
}

/// A PR's hunks from the forge's per-file patches. No file content is at hand, so every
/// range grows by `PAD` (Rust ones included). A file without a patch that is not added is
/// left out (binary, or too large: its lines are unknown) and marks the set truncated, as
/// does `cut` (the file list itself was cut).
pub fn from_patches(files: &[PatchFile<'_>], cut: bool) -> HunkSet {
    let mut truncated = cut;
    let mut out = Vec::new();
    for f in files {
        if f.filename.is_empty() || f.filename.len() > MAX_PATH {
            continue;
        }
        let status = match f.status.unwrap_or("modified") {
            "added" => "added",
            "removed" => "deleted",
            "renamed" => "renamed",
            _ => "modified",
        };
        let ranges = if status == "added" {
            Vec::new()
        } else {
            match f.patch {
                Some(p) => widen(f.filename, &patch_ranges(p), None),
                None => {
                    truncated = true;
                    continue;
                }
            }
        };
        out.push(FileHunks {
            path: f.filename.to_string(),
            old_path: (status == "renamed")
                .then(|| f.previous_filename.map(str::to_string))
                .flatten(),
            status: status.to_string(),
            ranges: ranges.into_iter().map(|(s, e)| [s, e]).collect(),
        });
    }
    cap(HunkSet {
        base: None,
        files: out,
        truncated,
    })
}

/// `set` within the caps: at most `MAX_RANGES` ranges per file (the last one kept spans the
/// rest), at most `MAX_FILES` files and `MAX_BYTES` of serialized files. Anything cut marks
/// it truncated. Each file's ranges are sorted, merged and checked (start at least 1, end not
/// before start; bad ones dropped), so a set from any sender is well formed once capped.
pub fn cap(mut set: HunkSet) -> HunkSet {
    let mut bytes = 0usize;
    let mut kept = Vec::with_capacity(set.files.len().min(MAX_FILES));
    for mut f in std::mem::take(&mut set.files) {
        if f.path.is_empty() || f.path.len() > MAX_PATH {
            continue;
        }
        let ranges: Vec<(u32, u32)> = f
            .ranges
            .iter()
            .filter(|[s, e]| *s >= 1 && e >= s)
            .map(|[s, e]| (*s, *e))
            .collect();
        let mut ranges = merge(ranges, 0);
        if ranges.len() > MAX_RANGES {
            let last = ranges.last().map_or(0, |r| r.1);
            ranges.truncate(MAX_RANGES);
            if let Some(r) = ranges.last_mut() {
                r.1 = last;
            }
        }
        f.ranges = ranges.into_iter().map(|(s, e)| [s, e]).collect();
        let size = serde_json::to_string(&f).map_or(usize::MAX, |s| s.len() + 1);
        if kept.len() >= MAX_FILES || bytes.saturating_add(size) > MAX_BYTES {
            set.truncated = true;
            break;
        }
        bytes += size;
        kept.push(f);
    }
    set.files = kept;
    set
}

#[cfg(test)]
mod tests {
    use super::*;

    type Parsed = (String, &'static str, Vec<(u32, u32)>);

    fn ranges(diff: &str) -> Vec<Parsed> {
        parse_diff(diff)
            .into_iter()
            .map(|f| (f.path, f.status, f.ranges))
            .collect()
    }

    #[test]
    fn unified_zero_hunks_become_base_ranges() {
        let diff = "\
diff --git a/src/a.rs b/src/a.rs
index 1111111..2222222 100644
--- a/src/a.rs
+++ b/src/a.rs
@@ -3 +3 @@ fn a() {
-    old();
+    new();
@@ -10,2 +9,0 @@
-gone
-gone too
@@ -20,0 +19,2 @@
+added
+added too
@@ -0,0 +1 @@
+// top
";
        assert_eq!(
            ranges(diff),
            vec![(
                "src/a.rs".into(),
                "modified",
                vec![(1, 1), (3, 3), (10, 11), (20, 21)]
            )]
        );
    }

    #[test]
    fn context_lines_only_move_the_position() {
        let patch = "@@ -1,7 +1,7 @@\n a\n b\n c\n-d\n+D\n e\n f\n g\n";
        assert_eq!(patch_ranges(patch), vec![(4, 4)]);
        // Two changes close together merge into one range.
        let patch = "@@ -1,4 +1,4 @@\n-a\n+A\n-b\n+B\n c\n d\n";
        assert_eq!(patch_ranges(patch), vec![(1, 2)]);
        // A "\ No newline" marker is no line.
        let patch = "@@ -5 +5 @@\n-x\n\\ No newline at end of file\n+y\n";
        assert_eq!(patch_ranges(patch), vec![(5, 5)]);
    }

    #[test]
    fn new_side_ranges_keep_added_lines_and_skip_removed_only_hunks() {
        let patch = "@@ -3,2 +3,3 @@\n old\n+new\n stay\n@@ -10 +11,0 @@\n-gone\n@@ -20,0 +20,2 @@\n+a\n+b\n";
        assert_eq!(patch_new_ranges(patch), vec![(4, 4), (20, 21)]);
    }

    #[test]
    fn whole_merge_patch_keeps_new_paths_and_new_side_ranges() {
        let patch = "diff --git a/old.rs b/new.rs\nrename from old.rs\nrename to new.rs\n@@ -2,2 +2,3 @@\n old\n+added\n stay\ndiff --git a/gone.rs b/gone.rs\ndeleted file mode 100644\n--- a/gone.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-gone\n";
        assert_eq!(
            new_ranges_by_file(patch),
            vec![("new.rs".into(), vec![(3, 3)])]
        );
    }

    #[test]
    fn renames_deletions_new_and_binary_files() {
        let diff = "\
diff --git a/old/name.rs b/new/name.rs
similarity index 90%
rename from old/name.rs
rename to new/name.rs
index 1..2 100644
--- a/old/name.rs
+++ b/new/name.rs
@@ -4 +4 @@
-x
+y
diff --git a/pure/rename.txt b/pure/moved.txt
similarity index 100%
rename from pure/rename.txt
rename to pure/moved.txt
diff --git a/gone.txt b/gone.txt
deleted file mode 100644
index 1..0
--- a/gone.txt
+++ /dev/null
@@ -1,3 +0,0 @@
-1
-2
-3
diff --git a/fresh.rs b/fresh.rs
new file mode 100644
index 0..1
--- /dev/null
+++ b/fresh.rs
@@ -0,0 +1,2 @@
+fn a() {}
+fn b() {}
diff --git a/logo.png b/logo.png
index 1..2 100644
Binary files a/logo.png and b/logo.png differ
diff --git \"a/sp ace/\\303\\251.txt\" \"b/sp ace/\\303\\251.txt\"
index 1..2 100644
--- \"a/sp ace/\\303\\251.txt\"
+++ \"b/sp ace/\\303\\251.txt\"
@@ -2 +2 @@
-a
+b
diff --git a/with space.md b/with space.md
index 1..2 100644
--- a/with space.md\t
+++ b/with space.md\t
@@ -7 +7 @@
-a
+b
";
        let files = parse_diff(diff);
        let got: Vec<_> = files
            .iter()
            .map(|f| {
                (
                    f.path.as_str(),
                    f.old_path.as_deref(),
                    f.status,
                    f.binary,
                    f.ranges.clone(),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (
                    "new/name.rs",
                    Some("old/name.rs"),
                    "renamed",
                    false,
                    vec![(4, 4)]
                ),
                (
                    "pure/moved.txt",
                    Some("pure/rename.txt"),
                    "renamed",
                    false,
                    vec![]
                ),
                ("gone.txt", None, "deleted", false, vec![(1, 3)]),
                ("fresh.rs", None, "added", false, vec![]),
                ("logo.png", None, "modified", true, vec![]),
                ("sp ace/é.txt", None, "modified", false, vec![(2, 2)]),
                ("with space.md", None, "modified", false, vec![(7, 7)]),
            ]
        );
        // Binary files are skipped once built; the added file has no base lines.
        let set = build(Some("b".into()), files, |_| None, false);
        let paths: Vec<_> = set.files.iter().map(|f| f.path.as_str()).collect();
        assert!(!paths.contains(&"logo.png"));
        let fresh = set.files.iter().find(|f| f.path == "fresh.rs").unwrap();
        assert!(fresh.ranges.is_empty());
        assert_eq!(fresh.status, "added");
    }

    const SRC: &str = r##"//! Module docs.
use std::fmt;

struct S {
    a: u8,
}

impl S {
    /// Makes one.
    #[inline]
    pub fn new() -> Self {
        let s = "{ not a brace";
        let c = '{';
        let r = r#"}"# ;
        // } in a comment
        /* { nested /* } */ } */
        Self { a: 1 }
    }

    fn other<'a>(&self, x: &'a str) -> impl fmt::Display + 'a {
        if x.is_empty() {
            return x;
        }
        x
    }
}

trait T {
    fn decl(&self);
}

fn free() {
    loop {}
}
"##;

    #[test]
    fn rust_blocks_skip_strings_chars_and_comments() {
        let blocks = rust_blocks(SRC);
        // `new` (docs and attribute included), `other`, the `impl`, and `free`; the
        // trait's declaration opens no block.
        assert!(blocks.contains(&(9, 18)), "{blocks:?}");
        assert!(blocks.contains(&(20, 25)), "{blocks:?}");
        assert!(blocks.contains(&(8, 26)), "{blocks:?}");
        assert!(blocks.contains(&(32, 34)), "{blocks:?}");
        assert_eq!(blocks.len(), 4, "{blocks:?}");
    }

    #[test]
    fn rust_ranges_widen_to_the_innermost_block() {
        // A line in `new` widens to `new`, not the whole `impl`.
        assert_eq!(widen("src/s.rs", &[(13, 13)], Some(SRC)), vec![(9, 18)]);
        // Nested braces inside `other`: still `other`.
        assert_eq!(widen("src/s.rs", &[(22, 22)], Some(SRC)), vec![(20, 25)]);
        // Between the methods, inside the `impl`: the `impl`.
        assert_eq!(widen("src/s.rs", &[(19, 19)], Some(SRC)), vec![(8, 26)]);
        // Spanning two functions: from the first's start to the second's end.
        assert_eq!(widen("src/s.rs", &[(13, 33)], Some(SRC)), vec![(9, 34)]);
        // Outside any block (the struct): ±PAD, clamped at line 1.
        assert_eq!(widen("src/s.rs", &[(4, 5)], Some(SRC)), vec![(1, 10)]);
        // Clamped at the file's end.
        assert_eq!(widen("src/s.rs", &[(35, 35)], Some(SRC)), vec![(30, 34)]);
        // No content at hand (a PR's patch): ±PAD, even for Rust.
        assert_eq!(widen("src/s.rs", &[(13, 13)], None), vec![(8, 18)]);
    }

    #[test]
    fn other_files_widen_by_pad_and_clamp() {
        let text = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n";
        assert_eq!(widen("a.md", &[(2, 2)], Some(text)), vec![(1, 7)]);
        assert_eq!(widen("a.md", &[(11, 12)], Some(text)), vec![(6, 12)]);
        // Two ranges whose widened spans meet merge.
        assert_eq!(
            widen("a.md", &[(2, 2), (10, 10)], Some(text)),
            vec![(1, 12)]
        );
        assert_eq!(widen("a.md", &[(30, 30)], None), vec![(25, 35)]);
    }

    #[test]
    fn pr_patches_become_a_padded_set() {
        let set = from_patches(
            &[
                PatchFile {
                    filename: "src/a.rs",
                    previous_filename: None,
                    status: Some("modified"),
                    patch: Some("@@ -10,3 +10,3 @@\n a\n-b\n+B\n c\n"),
                },
                PatchFile {
                    filename: "new.rs",
                    previous_filename: Some("old.rs"),
                    status: Some("renamed"),
                    patch: Some("@@ -1 +1 @@\n-x\n+y\n"),
                },
                PatchFile {
                    filename: "added.rs",
                    previous_filename: None,
                    status: Some("added"),
                    patch: None,
                },
                PatchFile {
                    filename: "big.bin",
                    previous_filename: None,
                    status: Some("modified"),
                    patch: None,
                },
            ],
            false,
        );
        assert!(
            set.base.is_none(),
            "GitHub patches do not identify their merge base"
        );
        assert!(set.truncated, "a file without a patch is unknown");
        assert_eq!(
            set.files,
            vec![
                FileHunks {
                    path: "src/a.rs".into(),
                    old_path: None,
                    status: "modified".into(),
                    ranges: vec![[6, 16]],
                },
                FileHunks {
                    path: "new.rs".into(),
                    old_path: Some("old.rs".into()),
                    status: "renamed".into(),
                    ranges: vec![[1, 6]],
                },
                FileHunks {
                    path: "added.rs".into(),
                    old_path: None,
                    status: "added".into(),
                    ranges: vec![],
                },
            ]
        );
    }

    #[test]
    fn a_header_with_a_multibyte_middle_never_panics() {
        // 13 bytes: the middle byte (6) is inside an `é`.
        let diff = "diff --git a/ééé b/xy\nindex 1..2 100644\n@@ -1 +1 @@\n-a\n+b\n";
        let files = parse_diff(diff);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "xy");
        assert_eq!(files[0].ranges, vec![(1, 1)]);
        // Unbalanced quotes and huge line numbers too.
        parse_diff("diff --git \"a/x\nrename from \"\\7\n");
        assert_eq!(
            patch_ranges("@@ -4294967295,0 +1 @@\n+x\n x\n-y\n"),
            vec![(u32::MAX - 1, u32::MAX)]
        );
    }

    #[test]
    fn byte_and_c_raw_strings_are_skipped() {
        let src = "fn a() {\n    let x = br#\"}\"#;\n    let y = br\"\\\";\n    let r#match = 1;\n}\nfn b() {\n}\n";
        assert_eq!(rust_blocks(src), vec![(1, 5), (6, 7)]);
        let src = "fn a() {\n    let z = cr##\"\"# }\"##;\n}\n";
        assert_eq!(rust_blocks(src), vec![(1, 3)]);
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(512))]

        /// Any text, diff-like or not, parses and widens without a panic.
        #[test]
        fn parsing_and_widening_never_panic(
            text in "(diff --git |@@ -|\\+|-| |\\n|a/|b/|\"|\\\\|é|日|[0-9]{1,10}|,|[{}()'#r;]|fn |impl |br|/\\*|\\*/|//|.){0,80}",
            noise in ".{0,40}",
            s in 0u32..u32::MAX,
            e in 0u32..u32::MAX,
        ) {
            let all = format!("{text}{noise}");
            let _ = parse_diff(&all);
            let _ = parse_diff(&format!("diff --git {all}"));
            let _ = patch_ranges(&all);
            let _ = rust_blocks(&all);
            let _ = widen("x.rs", &[(s, e), (e, s)], Some(&all));
            let _ = widen("x.md", &[(s, e)], None);
            let _ = cap(HunkSet {
                base: None,
                files: vec![FileHunks {
                    path: all.clone(),
                    old_path: None,
                    status: "modified".into(),
                    ranges: vec![[s, e], [e, s]],
                }],
                truncated: false,
            });
        }
    }

    #[test]
    fn caps_bound_the_set() {
        let file = |i: usize, ranges: Vec<[u32; 2]>| FileHunks {
            path: format!("f{i}.txt"),
            old_path: None,
            status: "modified".into(),
            ranges,
        };
        let many: Vec<[u32; 2]> = (0..100).map(|k| [k * 10 + 1, k * 10 + 2]).collect();
        let set = cap(HunkSet {
            base: None,
            files: vec![file(0, many), file(1, vec![[0, 3], [5, 4], [2, 2]])],
            truncated: false,
        });
        assert_eq!(set.files[0].ranges.len(), MAX_RANGES);
        assert_eq!(set.files[0].ranges.last(), Some(&[631, 992]));
        // Bad ranges dropped.
        assert_eq!(set.files[1].ranges, vec![[2, 2]]);
        assert!(!set.truncated);
        let set = cap(HunkSet {
            base: None,
            files: (0..MAX_FILES + 5).map(|i| file(i, vec![[1, 1]])).collect(),
            truncated: false,
        });
        assert_eq!(set.files.len(), MAX_FILES);
        assert!(set.truncated);
        let long = "x".repeat(900);
        let set = cap(HunkSet {
            base: None,
            files: (0..200)
                .map(|i| FileHunks {
                    path: format!("{long}{i}"),
                    ..file(i, vec![[1, 1]])
                })
                .collect(),
            truncated: false,
        });
        assert!(set.truncated);
        assert!(serde_json::to_string(&set.files).unwrap().len() <= MAX_BYTES + 2);
    }
}
