use std::os::fd::OwnedFd;
use std::path::Path;

use super::files;

const MAX_COMMAND: usize = 4096;

pub(super) struct Candidate {
    pub(super) command: String,
    pub(super) timeout: u64,
}

pub(super) fn classify(
    dir: &OwnedFd,
    text: &str,
    keep_locked: impl FnOnce(&str) -> bool,
) -> Result<Candidate, &'static str> {
    if text.contains("${{") {
        return Err("GitHub Actions expression");
    }
    let text = text.trim_matches([' ', '\t', '\r', '\n']);
    let mut words = words(text).ok_or("unsupported shell syntax")?;
    let args: Vec<_> = words.iter().map(|word| word.value.as_str()).collect();
    let tool = local_tool(&args);
    let is_gofmt = args.starts_with(&["gofmt"]);
    if is_test(&args) || is_test(tool) {
        return Err("test suite");
    }
    if args.iter().any(|arg| {
        let flag = arg.split('=').next().unwrap_or(arg);
        matches!(flag, "--fix" | "--write" | "--in-place" | "-w") || (is_gofmt && flag == "--w")
    }) {
        return Err("formatter or linter writes files");
    }
    let timeout = match tool {
        ["cargo", "clippy", ..] => 600,
        ["cargo", "fmt", rest @ ..] | ["black" | "prettier", rest @ ..]
            if rest
                .iter()
                .any(|flag| matches!(*flag, "--check" | "--list-different")) =>
        {
            60
        }
        ["gofmt", rest @ ..]
            if is_gofmt && rest.iter().any(|flag| matches!(*flag, "-l" | "-d")) =>
        {
            60
        }
        ["golangci-lint", "run", ..] | ["mypy" | "eslint", ..] => 180,
        ["helm", "lint", ..]
        | [
            "shellcheck" | "yamllint" | "markdownlint" | "markdownlint-cli" | "markdownlint-cli2",
            ..,
        ] => 60,
        [manager @ ("npm" | "pnpm" | "yarn" | "bun"), rest @ ..]
            if script_name(manager, rest).is_some_and(is_check_script) =>
        {
            180
        }
        _ => {
            let path = match args.as_slice() {
                [
                    "bash" | "sh" | "python" | "python3" | "node" | "ruby",
                    file,
                    ..,
                ] => file,
                [file, ..] if file.contains('/') => file,
                _ => return Err("unrecognized local check"),
            };
            if path.starts_with('-') {
                return Err("unsupported script interpreter or flag");
            }
            let path = Path::new(path);
            if path.is_absolute()
                || !path.to_str().is_some_and(|p| {
                    p.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"/_-. ".contains(&c))
                })
                || !files::regular_file(dir, path)
            {
                return Err("script is not a regular repository file");
            }
            if path.components().any(|component| {
                let name = component.as_os_str().to_string_lossy();
                has_prefix(&name, &["deploy", "publish", "release"])
            }) {
                return Err("deployment script");
            }
            120
        }
    };
    if args.starts_with(&["cargo"]) && !keep_locked(text) {
        let flags_end = args
            .iter()
            .position(|arg| *arg == "--")
            .unwrap_or(args.len());
        let mut index = 0;
        words.retain(|word| {
            let keep = index >= flags_end || word.value != "--locked";
            index += 1;
            keep
        });
    }
    let command = words
        .iter()
        .map(|word| word.raw)
        .collect::<Vec<_>>()
        .join(" ");
    let command = if is_gofmt {
        // Listing and older diff modes succeed even when files need formatting.
        // Keep their output and propagate errors, including newer diff exit codes.
        format!(
            "{{ output=$({command}); status=$?; \
             [ -z \"$output\" ] || printf '%s\\n' \"$output\"; \
             [ \"$status\" -eq 0 ] || exit \"$status\"; \
             [ -z \"$output\" ]; }}"
        )
    } else {
        command
    };
    Ok(Candidate { command, timeout })
}

/// Look through local package-runner forms without accepting arbitrary runner flags.
fn local_tool<'a>(args: &'a [&'a str]) -> &'a [&'a str] {
    match args {
        ["npx", "--no-install" | "--", rest @ ..]
        | ["npm" | "pnpm" | "bun", "exec" | "x", "--", rest @ ..] => rest,
        ["npx", rest @ ..] | ["pnpm" | "bun" | "yarn", "exec" | "x", rest @ ..] => rest,
        _ => args,
    }
}

fn script_name<'a>(manager: &str, args: &'a [&'a str]) -> Option<&'a str> {
    match args {
        ["run", name, ..] => Some(name),
        [name, ..] if matches!(manager, "pnpm" | "yarn" | "bun") => Some(name),
        _ => None,
    }
}

fn is_check_script(name: &str) -> bool {
    has_prefix(
        name,
        &[
            "lint",
            "typecheck",
            "type-check",
            "format:check",
            "fmt:check",
        ],
    )
}

fn is_test(args: &[&str]) -> bool {
    let path = match args {
        ["cargo", "test" | "nextest" | "bench", ..]
        | ["go" | "dotnet" | "bun" | "make", "test" | "tests", ..]
        | ["python" | "python3", "-m", "pytest" | "unittest", ..]
        | [
            "pytest" | "vitest" | "jest" | "mocha" | "ava" | "ctest" | "rspec" | "playwright",
            ..,
        ] => return true,
        [manager @ ("npm" | "pnpm" | "yarn" | "bun"), rest @ ..] => {
            let name = script_name(manager, rest).or_else(|| rest.first().copied());
            return name.is_some_and(|name| has_prefix(name, &["test", "tests", "e2e", "smoke"]));
        }
        [
            "bash" | "sh" | "python" | "python3" | "node" | "ruby",
            file,
            ..,
        ] => file,
        [file, ..] if file.contains('/') => file,
        _ => return false,
    };
    Path::new(path).components().any(|component| {
        has_prefix(
            &component.as_os_str().to_string_lossy(),
            &[
                "test",
                "tests",
                "spec",
                "specs",
                "e2e",
                "smoke",
                "run-tests",
                "run-test",
                "integration-tests",
                "unit-tests",
            ],
        )
    })
}

fn has_prefix(name: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|prefix| {
        name.strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with([':', '-', '_', '.']))
    })
}

struct Word<'a> {
    raw: &'a str,
    value: String,
}

/// The supported grammar is a single command with plain/quoted arguments and no shell
/// operators, substitutions or escapes. Retain original word boundaries and glob quoting.
fn words(text: &str) -> Option<Vec<Word<'_>>> {
    if text.is_empty() || text.len() > MAX_COMMAND {
        return None;
    }
    let mut words = Vec::new();
    let mut word_start = None;
    let mut value = String::new();
    let mut quote = None;
    for (i, c) in text.char_indices() {
        if matches!(c, '$' | '`' | '\\') || (c.is_control() && c != '\t') {
            return None;
        }
        if let Some(delimiter) = quote {
            if c == delimiter {
                quote = None;
            } else {
                value.push(c);
            }
            continue;
        }
        match c {
            ' ' | '\t' => {
                if let Some(start) = word_start.take() {
                    words.push(Word {
                        raw: &text[start..i],
                        value: std::mem::take(&mut value),
                    });
                }
            }
            '\'' | '"' => {
                word_start.get_or_insert(i);
                quote = Some(c);
            }
            ';' | '&' | '|' | '<' | '>' | '(' | ')' | '{' | '}' | '#' | '~' => return None,
            _ => {
                word_start.get_or_insert(i);
                value.push(c);
            }
        }
    }
    if let Some(start) = word_start {
        words.push(Word {
            raw: &text[start..],
            value,
        });
    }
    quote.is_none().then_some(words)
}
