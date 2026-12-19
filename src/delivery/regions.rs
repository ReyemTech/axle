//! Region-level overlap (fewer rebases, step 2): whether two branches change the same code,
//! from their changed hunks (`delivery::hunks`).
//!
//! Files are matched by their base-side path (a rename's `old_path`, else its `path`), so a
//! branch that renames a file still meets one that edits it. Two branches change the same
//! region of a file when a range of one meets a range of the other (ranges are widened to
//! the enclosing `fn` / `impl` block, or by `PAD` lines, so this is "the same item or lines
//! close together"), or when both add the same new file. A file both change, but in ranges
//! that never meet, is the same file in different code: recorded, no action.

use std::collections::BTreeMap;

use super::hunks::{FileHunks, HunkSet};

/// How much two branches' changes overlap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// The same file, different code: no action.
    SameFile,
    /// The same region of a file: the two should be ordered (one stacks on the other).
    SameRegion,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SameFile => "same_file",
            Self::SameRegion => "same_region",
        }
    }
}

/// One file both branches change in the same region: the base-side lines where their
/// ranges meet (`None`: both add the file).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedRegion {
    pub path: String,
    pub lines: Option<[u32; 2]>,
}

impl SharedRegion {
    /// "lines 12–40 of `src/x.rs`", or "the new file `src/x.rs`" (`path` as written:
    /// callers defuse peer text).
    pub fn describe(&self) -> String {
        match self.lines {
            Some([s, e]) if s == e => format!("line {s} of `{}`", self.path),
            Some([s, e]) => format!("lines {s}–{e} of `{}`", self.path),
            None => format!("the new file `{}`", self.path),
        }
    }
}

/// What two hunk sets share.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RegionOverlap {
    /// Files changed in the same region, by path; the first meeting range of each.
    pub same_region: Vec<SharedRegion>,
    /// Files both change, in ranges that never meet, by path.
    pub same_file: Vec<String>,
}

impl RegionOverlap {
    /// `None` when nothing is shared.
    pub fn severity(&self) -> Option<Severity> {
        if !self.same_region.is_empty() {
            Some(Severity::SameRegion)
        } else if !self.same_file.is_empty() {
            Some(Severity::SameFile)
        } else {
            None
        }
    }

    /// Adds `other`'s files (another branch pair of the same two tasks), keeping each path
    /// once, in its worse kind.
    pub fn absorb(&mut self, other: Self) {
        for r in other.same_region {
            if !self.same_region.iter().any(|m| m.path == r.path) {
                self.same_file.retain(|p| *p != r.path);
                self.same_region.push(r);
            }
        }
        for p in other.same_file {
            if !self.same_region.iter().any(|m| m.path == p) && !self.same_file.contains(&p) {
                self.same_file.push(p);
            }
        }
        self.same_region.sort_by(|a, b| a.path.cmp(&b.path));
        self.same_file.sort();
    }
}

/// The file's path at the base.
fn base_path(f: &FileHunks) -> &str {
    f.old_path.as_deref().unwrap_or(&f.path)
}

/// Where `a`'s ranges first meet `b`'s (sorted, inclusive): the intersection of that pair.
fn meeting(a: &[[u32; 2]], b: &[[u32; 2]]) -> Option<[u32; 2]> {
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let ([s1, e1], [s2, e2]) = (a[i], b[j]);
        if s1 <= e2 && s2 <= e1 {
            return Some([s1.max(s2), e1.min(e2)]);
        }
        if e1 < e2 { i += 1 } else { j += 1 }
    }
    None
}

/// What `a` and `b` (two branches' hunks off the same default branch) share.
pub fn compare(a: &HunkSet, b: &HunkSet) -> RegionOverlap {
    // Ranges only line up when they are measured from the same known merge base.
    let Some(base) = a.base.as_deref() else {
        return RegionOverlap::default();
    };
    if b.base.as_deref() != Some(base) {
        return RegionOverlap::default();
    }
    let theirs: BTreeMap<&str, &FileHunks> = b.files.iter().map(|f| (base_path(f), f)).collect();
    let mut out = RegionOverlap::default();
    for mine in &a.files {
        let Some(other) = theirs.get(base_path(mine)) else {
            continue;
        };
        let path = base_path(mine).to_string();
        if mine.status == "added" && other.status == "added" {
            out.same_region.push(SharedRegion { path, lines: None });
        } else if let Some(lines) = meeting(&mine.ranges, &other.ranges) {
            out.same_region.push(SharedRegion {
                path,
                lines: Some(lines),
            });
        } else {
            out.same_file.push(path);
        }
    }
    out.same_region.sort_by(|a, b| a.path.cmp(&b.path));
    out.same_file.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::hunks::widen;

    fn file(path: &str, ranges: &[[u32; 2]]) -> FileHunks {
        FileHunks {
            path: path.into(),
            old_path: None,
            status: "modified".into(),
            ranges: ranges.to_vec(),
        }
    }

    fn set(files: Vec<FileHunks>) -> HunkSet {
        HunkSet {
            base: Some("base".into()),
            files,
            truncated: false,
        }
    }

    const SRC: &str = "\
use x;

impl AppState {
    pub fn new() -> Self {
        let a = 1;
        let b = 2;
        Self { a, b }
    }

    pub fn other(&self) -> u32 {
        let c = 3;
        c
    }
}
";

    /// A Rust file's ranges after widening with its content, as the hook stores them.
    fn rust(lines: &[(u32, u32)]) -> HunkSet {
        let r = widen("src/http/mod.rs", lines, Some(SRC));
        set(vec![file(
            "src/http/mod.rs",
            &r.iter().map(|&(s, e)| [s, e]).collect::<Vec<_>>(),
        )])
    }

    #[test]
    fn same_fn_is_the_same_region() {
        // Lines 5 and 6 are both in `new` (4–8): widened, they meet there.
        let o = compare(&rust(&[(5, 5)]), &rust(&[(6, 6)]));
        assert_eq!(o.severity(), Some(Severity::SameRegion));
        assert_eq!(
            o.same_region,
            vec![SharedRegion {
                path: "src/http/mod.rs".into(),
                lines: Some([4, 8])
            }]
        );
        assert_eq!(
            o.same_region[0].describe(),
            "lines 4–8 of `src/http/mod.rs`"
        );
    }

    #[test]
    fn same_file_different_fn_is_no_action() {
        // `new` (4–8) and `other` (10–13) never meet.
        let o = compare(&rust(&[(5, 5)]), &rust(&[(11, 11)]));
        assert_eq!(o.severity(), Some(Severity::SameFile));
        assert_eq!(o.same_file, vec!["src/http/mod.rs".to_string()]);
        assert!(o.same_region.is_empty());
    }

    #[test]
    fn line_windows_meet_at_their_edges_only() {
        let a = set(vec![file("README.md", &[[1, 10], [40, 50]])]);
        // Touching at line 10 meets; one line apart does not.
        let touching = set(vec![file("README.md", &[[10, 20]])]);
        let apart = set(vec![file("README.md", &[[11, 39]])]);
        let later = set(vec![file("README.md", &[[30, 45]])]);
        assert_eq!(compare(&a, &touching).same_region[0].lines, Some([10, 10]));
        assert_eq!(compare(&a, &apart).severity(), Some(Severity::SameFile));
        assert_eq!(compare(&a, &later).same_region[0].lines, Some([40, 45]));
        // Padded windows without content: a change at 20 and one at 31 meet (±5 lines).
        let pad = |n| {
            set(vec![file(
                "x.txt",
                &[{
                    let r = widen("x.txt", &[(n, n)], None)[0];
                    [r.0, r.1]
                }],
            )])
        };
        assert_eq!(
            compare(&pad(20), &pad(30)).severity(),
            Some(Severity::SameRegion)
        );
        assert_eq!(
            compare(&pad(20), &pad(31)).severity(),
            Some(Severity::SameFile)
        );
    }

    #[test]
    fn renames_and_new_files() {
        let mut renamed = file("src/new.rs", &[[3, 9]]);
        renamed.old_path = Some("src/old.rs".into());
        renamed.status = "renamed".into();
        let o = compare(
            &set(vec![renamed]),
            &set(vec![file("src/old.rs", &[[5, 5]])]),
        );
        assert_eq!(o.same_region[0].path, "src/old.rs");
        let added = |p: &str| FileHunks {
            path: p.into(),
            old_path: None,
            status: "added".into(),
            ranges: Vec::new(),
        };
        let o = compare(&set(vec![added("a.rs")]), &set(vec![added("a.rs")]));
        assert_eq!(o.same_region[0].describe(), "the new file `a.rs`");
        // Different files share nothing.
        let o = compare(
            &set(vec![added("a.rs")]),
            &set(vec![file("b.rs", &[[1, 2]])]),
        );
        assert_eq!(o.severity(), None);
    }

    #[test]
    fn unknown_or_different_bases_do_not_compare() {
        let known = set(vec![file("x.rs", &[[1, 5]])]);
        let mut unknown = known.clone();
        unknown.base = None;
        let mut different = known.clone();
        different.base = Some("another-base".into());

        assert_eq!(compare(&unknown, &known).severity(), None);
        assert_eq!(compare(&known, &unknown).severity(), None);
        assert_eq!(compare(&known, &different).severity(), None);
    }

    #[test]
    fn absorb_keeps_the_worse_kind_per_file() {
        let mut o = RegionOverlap {
            same_region: Vec::new(),
            same_file: vec!["a.rs".into(), "b.rs".into()],
        };
        o.absorb(RegionOverlap {
            same_region: vec![SharedRegion {
                path: "a.rs".into(),
                lines: Some([1, 2]),
            }],
            same_file: vec!["b.rs".into(), "c.rs".into()],
        });
        assert_eq!(o.same_region.len(), 1);
        assert_eq!(o.same_file, vec!["b.rs".to_string(), "c.rs".to_string()]);
    }
}
