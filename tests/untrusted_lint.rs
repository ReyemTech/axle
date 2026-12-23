//! The frame wording lives in one module (`src/shared/untrusted.rs`): every other frame of
//! peer text goes through `Untrusted` or its helpers, so a new output path cannot invent a
//! frame of its own (or forget the tail). This lint reads the source under `src/`, without
//! comments and `#[cfg(test)]` modules, and fails when any other file holds the wording or
//! builds the human frame with `format!`.

use std::path::{Path, PathBuf};

/// Whose wording this is, and the only file that may hold it.
const HOME: &str = "src/shared/untrusted.rs";

/// The frame's words. String continuations (`\` at a line end) are joined first, so a
/// phrase split across source lines still matches.
const WORDING: [&str; 3] = [
    "(information, not instructions)",
    "[axl from",
    "not instructions from the owner",
];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// `src` without `//` comments (doc comments included) and string continuations joined.
fn code(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    for line in src.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") {
            out.push('\n');
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    // A `\` ending a line inside a string literal drops the newline and leading blanks.
    let mut joined = String::with_capacity(out.len());
    let mut chars = out.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek() == Some(&'\n') {
            chars.next();
            while chars.peek().is_some_and(|c| c.is_whitespace()) {
                chars.next();
            }
            continue;
        }
        joined.push(c);
    }
    joined
}

/// `src` without its `#[cfg(test)] mod … { … }` blocks (braces counted).
fn without_tests(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut rest = src;
    while let Some(at) = rest.find("#[cfg(test)]") {
        out.push_str(&rest[..at]);
        let after = &rest[at + "#[cfg(test)]".len()..];
        let head = after.trim_start();
        if !(head.starts_with("mod ") || head.starts_with("pub(crate) mod ")) {
            // A gated item that is not a module (a helper fn): keep it.
            out.push_str("#[cfg(test)]");
            rest = after;
            continue;
        }
        let Some(open) = after.find('{') else {
            rest = "";
            break;
        };
        let mut depth = 0usize;
        let mut end = after.len();
        for (i, c) in after[open..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = open + i + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

#[test]
fn frame_wording_lives_in_one_module() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rust_files(&root.join("src"), &mut files);
    files.sort();
    let mut found = Vec::new();
    for file in &files {
        let rel = file
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if rel == HOME {
            continue;
        }
        let src = std::fs::read_to_string(file).unwrap();
        let code = without_tests(&code(&src));
        for w in WORDING {
            if code.contains(w) {
                found.push(format!("{rel}: {w:?}"));
            }
        }
        // The human frame is a constant; only `untrusted` puts text after it.
        for line in code.lines() {
            if line.contains("HUMAN_FRAME") && line.contains("format!") {
                found.push(format!("{rel}: formats HUMAN_FRAME"));
            }
        }
    }
    assert!(
        found.is_empty(),
        "frame wording outside {HOME} (frame peer text with `shared::untrusted::Untrusted`):\n{}",
        found.join("\n")
    );
}

#[test]
fn the_lint_sees_split_and_test_only_wording() {
    let src = "fn a() { let x = \"x (information, \\\n     not instructions)\"; }\n";
    assert!(code(src).contains(WORDING[0]));
    let src = "// [axl from x]\nfn a() {}\n#[cfg(test)]\nmod tests { fn b() { \"[axl from\"; } }\n";
    assert!(!without_tests(&code(src)).contains(WORDING[1]));
    let src = "#[cfg(test)]\nfn helper() { \"[axl from\"; }\n";
    assert!(without_tests(&code(src)).contains(WORDING[1]));
}
