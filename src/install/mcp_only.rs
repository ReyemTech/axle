//! Shared parts of the MCP-only harness editors (Qwen Code, Goose, DeepSeek Harness):
//! the instructions block file, and comment-preserving YAML blocks. These harnesses get
//! the `axl bridge` MCP server and the instructions, and no hooks: mail is pulled with
//! `fetch_inbox` inside a turn, and axl never wakes them.

use std::path::{Path, PathBuf};

use super::claude_code::read;
use super::{
    EditError, EntryKind, FileEdit, Harness, INSTRUCTIONS, Manifest, ManifestEntry, Plan,
    remove_block, upsert_block,
};

pub const YAML_START: &str = "# >>> axle >>>";
pub const YAML_END: &str = "# <<< axle <<<";

pub(super) fn entry(
    harness: Harness,
    file: &Path,
    kind: EntryKind,
    key: &str,
    original: Option<serde_json::Value>,
) -> ManifestEntry {
    ManifestEntry {
        harness,
        file: file.to_path_buf(),
        kind,
        key: key.to_string(),
        original,
    }
}

pub(super) fn mine(manifest: &Manifest, h: Harness) -> Vec<&ManifestEntry> {
    manifest.entries.iter().filter(|e| e.harness == h).collect()
}

pub(super) fn created(mine: &[&ManifestEntry], file: &Path) -> bool {
    mine.iter()
        .any(|e| e.file == file && e.kind == EntryKind::CreatedFile)
}

/// Plans the `# >>> axle >>>` instructions block in `file` (a markdown instructions file).
pub(super) fn plan_instructions(
    h: Harness,
    file: &Path,
    plan: &mut Plan,
    entries: &mut Vec<ManifestEntry>,
) -> Result<(), EditError> {
    let before = read(file)?;
    let after = upsert_block(before.as_deref().unwrap_or(""), INSTRUCTIONS).map_err(|e| {
        EditError::NeedsManual {
            reason: e.describe(file),
            snippet: INSTRUCTIONS.to_string(),
            file: file.to_path_buf(),
        }
    })?;
    if before.is_none() {
        entries.push(entry(h, file, EntryKind::CreatedFile, "file", None));
    }
    entries.push(entry(h, file, EntryKind::Block, "block", None));
    plan.edits.push(FileEdit {
        path: file.to_path_buf(),
        before,
        after: Some(after),
    });
    Ok(())
}

/// Plans removing the instructions block from `file`, when the manifest recorded one.
pub(super) fn plan_remove_instructions(
    mine: &[&ManifestEntry],
    file: &Path,
    plan: &mut Plan,
) -> Result<(), EditError> {
    if !mine.iter().any(|e| e.file == file && e.key == "block") {
        return Ok(());
    }
    let Some(before) = read(file)? else {
        return Ok(());
    };
    let after = remove_block(&before).map_err(|e| EditError::NeedsManual {
        reason: e.describe(file),
        snippet: "remove the `# >>> axle >>>` block by hand".into(),
        file: file.to_path_buf(),
    })?;
    let gone = created(mine, file) && after.trim().is_empty();
    plan.edits.push(FileEdit {
        path: file.to_path_buf(),
        before: Some(before),
        after: (!gone).then_some(after),
    });
    Ok(())
}

/// A YAML scalar: plain when that is unambiguous, else single-quoted.
pub(super) fn yaml_str(s: &str) -> String {
    let plain = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+@".contains(c))
        && s != "-"
        && !matches!(
            s,
            "true" | "false" | "null" | "yes" | "no" | "on" | "off" | "~"
        )
        && s.parse::<f64>().is_err();
    if plain {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "''"))
    }
}

fn is_marker(line: &str, marker: &str) -> bool {
    line.trim_end_matches(['\r', '\n']).trim_start() == marker
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

/// Lines that carry YAML content: not blank, not a comment.
fn significant(line: &str) -> bool {
    let t = line.trim();
    !t.is_empty() && !t.starts_with('#')
}

/// The key of a column-0 `key: rest` line, plain or quoted (`"key":`, `'key':`), and what
/// follows the colon. `None` for anything else: comments, indented lines, list items,
/// anchors, tags, `? ` keys and flow collections.
fn top_key(line: &str) -> Option<(String, &str)> {
    let line = line.trim_end_matches(['\r', '\n']);
    let first = line.chars().next()?;
    if first == ' ' || first == '\t' || first == '#' {
        return None;
    }
    let (key, after) = if first == '"' || first == '\'' {
        let close = line[1..].find(first)? + 1;
        (
            line[1..close].to_string(),
            line[close + 1..].trim_start_matches(' '),
        )
    } else {
        if "-?&*!{[|>%@`".contains(first) {
            return None;
        }
        let colon = line
            .char_indices()
            .find(|&(i, c)| c == ':' && line[i + 1..].chars().next().is_none_or(|n| n == ' '))?
            .0;
        (line[..colon].trim_end().to_string(), &line[colon..])
    };
    let rest = after.strip_prefix(':')?;
    (rest.is_empty() || rest.starts_with(' ')).then_some((key, rest))
}

/// `(start, end)` line indexes of the managed block, `Err(line)` for an orphan start.
fn range(lines: &[&str]) -> Result<Option<(usize, usize)>, usize> {
    let Some(start) = lines.iter().position(|l| is_marker(l, YAML_START)) else {
        return Ok(None);
    };
    match lines[start + 1..]
        .iter()
        .position(|l| is_marker(l, YAML_END))
    {
        Some(off) => Ok(Some((start, start + 1 + off))),
        None => Err(start + 1),
    }
}

fn orphan(file: &Path, line: usize, snippet: &str) -> EditError {
    EditError::NeedsManual {
        file: file.to_path_buf(),
        reason: format!(
            "{}:{line}: `{YAML_START}` has no matching `{YAML_END}`; add the end line or remove the start line, then re-run",
            file.display()
        ),
        snippet: snippet.to_string(),
    }
}

fn indented(body: &str, indent: usize) -> String {
    let pad = " ".repeat(indent);
    body.lines()
        .map(|l| {
            if l.is_empty() {
                "\n".to_string()
            } else {
                format!("{pad}{l}\n")
            }
        })
        .collect()
}

fn with_newline(mut s: String) -> String {
    if !s.is_empty() && !s.ends_with('\n') {
        s.push('\n');
    }
    s
}

fn is_yaml_document_marker(line: &str, marker: &str) -> bool {
    let line = line.trim_end_matches(['\r', '\n']);
    let Some(suffix) = line.strip_prefix(marker) else {
        return false;
    };
    suffix.chars().all(char::is_whitespace)
        || (suffix.chars().next().is_some_and(char::is_whitespace)
            && suffix.trim_start().starts_with('#'))
}

fn has_inline_yaml_document_start(line: &str) -> bool {
    let line = line.trim_end_matches(['\r', '\n']);
    let Some(content) = line.strip_prefix("---") else {
        return false;
    };
    let content = content.trim_start();
    !content.is_empty() && !content.starts_with('#')
}

/// `body` between the markers, all at `indent`.
fn marked(body: &str, indent: usize) -> String {
    let pad = " ".repeat(indent);
    format!(
        "{pad}{YAML_START}\n{}{pad}{YAML_END}\n",
        indented(body, indent)
    )
}

/// Goose: puts `body` (the `axle:` mapping, at indent 0) under the top-level `extensions:`
/// key as a marked block. Text is edited in place, so comments and every other key survive.
/// A block that is already there is replaced at its own indent. When the file has no
/// `extensions:` key, axl adds the key *outside* the markers (the returned flag is true),
/// so extensions the user adds later sit beside the block, not inside it. A file whose
/// `extensions` is not a plain block mapping, that already has an unmanaged `axle` entry,
/// or that has multiple YAML documents is a manual step.
pub fn upsert_extension(
    file: &Path,
    text: &str,
    body: &str,
    snippet: &str,
) -> Result<(String, bool), EditError> {
    let manual = |reason: &str| EditError::NeedsManual {
        file: file.to_path_buf(),
        reason: reason.into(),
        snippet: snippet.to_string(),
    };
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    if lines
        .iter()
        .any(|line| has_inline_yaml_document_start(line))
    {
        return Err(manual(
            "it has a YAML document-start marker with inline content; axl will not edit it",
        ));
    }
    let first_significant = lines.iter().position(|line| significant(line));
    let document_starts: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| is_yaml_document_marker(line, "---").then_some(index))
        .collect();
    let document_ends: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| is_yaml_document_marker(line, "...").then_some(index))
        .collect();
    if document_starts
        .iter()
        .any(|index| Some(*index) != first_significant)
        || document_ends.len() > 1
        || document_ends.first().is_some_and(|end| {
            lines
                .iter()
                .skip(end + 1)
                .any(|line| significant(line) && !is_yaml_document_marker(line, "---"))
        })
    {
        return Err(manual(
            "it contains multiple YAML documents; axl will not edit it",
        ));
    }
    let root = lines
        .iter()
        .enumerate()
        .find(|(index, line)| significant(line) && !document_starts.contains(index));
    if root.is_some_and(|(_, line)| line.starts_with([' ', '\t'])) {
        return Err(manual(
            "its root mapping is indented; axl will not edit it",
        ));
    }
    let trailing_end = document_ends.first().copied();
    if let Some((start, end)) = range(&lines).map_err(|l| orphan(file, l, snippet))? {
        // Keep the indent the block already has, so it stays level with its siblings.
        // Only a block at column 0 (never written by axl) falls back to the default.
        let indent = indent_of(lines[start]);
        let block = marked(body, if indent == 0 { 2 } else { indent });
        let mut out: String = lines[..start].concat();
        out.push_str(&block);
        out.push_str(&lines[end + 1..].concat());
        return Ok((out, false));
    }
    if lines.iter().any(|l| significant(l) && l.starts_with('\t')) {
        return Err(manual(
            "it indents with a tab, which YAML does not allow; axl will not edit it",
        ));
    }
    if let Some(first) = lines
        .iter()
        .find(|line| significant(line) && !is_yaml_document_marker(line, "---"))
        && (first.starts_with('{') || first.starts_with('['))
    {
        return Err(manual(
            "its top level is not a plain block mapping (flow style); axl will not edit it",
        ));
    }
    let mut headers = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| top_key(l).is_some_and(|(k, _)| k == "extensions"));
    let header = headers.next().map(|(i, _)| i);
    if headers.next().is_some() {
        return Err(manual(
            "`extensions` appears more than once at the top level",
        ));
    }
    // A top-level line naming `extensions` in a form top_key cannot read (an anchor, a
    // tag, a `? ` complex key) is never guessed at: appending a second key would break
    // the file.
    if lines.iter().any(|l| {
        indent_of(l) == 0 && significant(l) && top_key(l).is_none() && l.contains("extensions")
    }) {
        return Err(manual(
            "`extensions` is written in a form axl cannot read; axl will not edit it",
        ));
    }
    match header {
        None => {
            let mut out = String::new();
            if let Some(end) = trailing_end {
                out.push_str(&lines[..end].concat());
            } else {
                out.push_str(text);
            }
            out = with_newline(out);
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str("extensions:\n");
            out.push_str(&marked(body, 2));
            if let Some(end) = trailing_end {
                out.push_str(&lines[end..].concat());
            }
            Ok((out, true))
        }
        Some(h) => {
            let rest = top_key(lines[h]).map_or("?", |(_, r)| r).trim();
            if !(rest.is_empty() || rest.starts_with('#')) {
                return Err(manual(
                    "`extensions` is not a block mapping (it is empty, inline or null); axl will not rewrite it",
                ));
            }
            // The children: the lines after the header up to the next top-level content.
            let mut child_indent: Option<usize> = None;
            for l in &lines[h + 1..] {
                if !significant(l) {
                    continue;
                }
                let ind = indent_of(l);
                if ind == 0 {
                    break;
                }
                let c = *child_indent.get_or_insert(ind);
                if ind == c {
                    let key = l.trim_start();
                    if ["axle:", "'axle':", "\"axle\":"]
                        .iter()
                        .any(|k| key.starts_with(k))
                    {
                        return Err(manual(
                            "`extensions` already has an `axle` entry that axl did not write; remove it or skip this harness",
                        ));
                    }
                }
            }
            if child_indent.is_none()
                && lines[h + 1..]
                    .iter()
                    .find(|l| significant(l))
                    .is_some_and(|l| l.starts_with("- ") || l.trim_end() == "-")
            {
                return Err(manual(
                    "`extensions` is a list, not a mapping; axl will not edit it",
                ));
            }
            let mut out = with_newline(lines[..=h].concat());
            out.push_str(&marked(body, child_indent.unwrap_or(2)));
            out.push_str(&lines[h + 1..].concat());
            Ok((out, false))
        }
    }
}

/// Removes the top-level `extensions:` key axl created, and the blank line before it, but
/// only when no entry is left under it.
pub fn remove_empty_extensions(text: &str) -> String {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let Some(h) = lines.iter().position(|l| {
        top_key(l).is_some_and(|(k, rest)| {
            let rest = rest.trim();
            k == "extensions" && (rest.is_empty() || rest.starts_with('#'))
        })
    }) else {
        return text.to_string();
    };
    // Blank and comment lines (at any indent) say nothing; the first content line decides:
    // indented means the mapping still has an entry, column 0 means it is empty.
    let used = lines[h + 1..]
        .iter()
        .find(|l| significant(l))
        .is_some_and(|l| indent_of(l) > 0);
    if used {
        return text.to_string();
    }
    let mut start = h;
    if start > 0 && lines[start - 1].trim().is_empty() {
        start -= 1;
    }
    let mut out: String = lines[..start].concat();
    out.push_str(&lines[h + 1..].concat());
    out
}

/// DeepSeek: appends `body` (a top-level patch, `- insert: ...`) as a marked block at the
/// end of the patch list. The file must be empty or a block list at column 0; its other
/// patches and any `!!js` expressions are never parsed or evaluated. `unmanaged` is a text
/// that, found outside the block, means someone already added an entry by hand.
pub fn upsert_patch(
    file: &Path,
    text: &str,
    body: &str,
    unmanaged: &str,
    snippet: &str,
) -> Result<String, EditError> {
    let manual = |reason: &str| EditError::NeedsManual {
        file: file.to_path_buf(),
        reason: reason.into(),
        snippet: snippet.to_string(),
    };
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let block = format!(
        "{YAML_START}\n{}{YAML_END}\n",
        with_newline(body.to_string())
    );
    if let Some((start, end)) = range(&lines).map_err(|l| orphan(file, l, snippet))? {
        let mut out: String = lines[..start].concat();
        out.push_str(&block);
        out.push_str(&lines[end + 1..].concat());
        return Ok(out);
    }
    if text.contains(unmanaged) {
        return Err(manual(
            "it already has an axle entry that axl did not write; review it by hand",
        ));
    }
    if lines.iter().any(|l| {
        let t = l.trim_end();
        t == "---" || t == "..." || t.starts_with("--- ")
    }) {
        return Err(manual("it has YAML document markers; axl will not edit it"));
    }
    if let Some(first) = lines.iter().find(|l| significant(l)) {
        let ok = indent_of(first) == 0 && (first.starts_with("- ") || first.trim_end() == "-");
        if !ok {
            return Err(manual(
                "it is not a block list of patches at column 0; axl will not edit it",
            ));
        }
    }
    let mut out = with_newline(text.to_string());
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(&block);
    Ok(out)
}

/// Removes the managed block (and, for a block at column 0, the blank line before it),
/// undoing `upsert_extension` / `upsert_patch` exactly when the text ended in a newline.
pub fn remove_yaml_block(file: &Path, text: &str) -> Result<String, EditError> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let range =
        range(&lines).map_err(|l| orphan(file, l, "remove the `# >>> axle >>>` block by hand"))?;
    let Some((mut start, end)) = range else {
        return Ok(text.to_string());
    };
    if indent_of(lines[start]) == 0
        && start > 0
        && lines[start - 1].trim_end_matches(['\r', '\n']).is_empty()
    {
        start -= 1;
    }
    let mut out: String = lines[..start].concat();
    out.push_str(&lines[end + 1..].concat());
    Ok(out)
}

/// The distinct files the manifest recorded under `key`.
pub(super) fn files_of(mine: &[&ManifestEntry], key: &str) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = Vec::new();
    for e in mine.iter().filter(|e| e.key == key) {
        if !files.contains(&e.file) {
            files.push(e.file.clone());
        }
    }
    files
}
