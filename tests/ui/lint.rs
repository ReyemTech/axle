//! Lints over the templates and the stylesheet (spec §B.5).
//!
//! - **Component ratchet.** A page (any `templates/*.html`, not `templates/components/`)
//!   must not hand-write markup a component covers. `templates/components/lint-baseline.txt`
//!   lists today's count per file and rule for the pages not migrated yet; a count may only
//!   fall. When one falls, lower it in the baseline in the same change (or run with
//!   `AXL_LINT_BASELINE=update` to rewrite the file). The last UI phase deletes the baseline.
//! - **CSRF.** Every `<form method="post">` in a template carries the CSRF component.
//! - **CSS twins.** No selector is defined twice in the same context of `static/app.css`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// `(rule, what to look for, what to use instead)`.
const RULES: &[(&str, &str, &str)] = &[
    (
        "csrf",
        r#"name="csrf""#,
        "{% call ui::csrf(token) %} or forms::action_form",
    ),
    ("pill", r#"class="project""#, "{% call ui::pill(p) %}"),
    (
        "aspect",
        r#"class="aspect""#,
        "{% call ui::state(aspect, word) %}",
    ),
    (
        "chip",
        r#"class="chip"#,
        "ui::chip / ui::chip_link / ui::chip_quiet / chips::delivery",
    ),
    ("all-projects", ">All projects<", "ProjectPicker::with_all"),
    ("confirm", "data-confirm", "ConfirmDialog"),
    ("table", "<table", "DataTable"),
    ("page-head", r#"class="page-head""#, "layout::page_head"),
    ("empty", r#"class="empty""#, "ui::empty"),
];

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn baseline_path() -> PathBuf {
    root().join("templates/components/lint-baseline.txt")
}

/// The pages: every template directly under `templates/` (components are exempt).
fn pages() -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = std::fs::read_dir(root().join("templates"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "html"))
        .map(|p| {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            (name, std::fs::read_to_string(&p).unwrap())
        })
        .collect();
    out.sort();
    out
}

fn counts() -> BTreeMap<(String, String), usize> {
    let mut found = BTreeMap::new();
    for (file, body) in pages() {
        for (rule, needle, _) in RULES {
            let n = body.matches(needle).count();
            if n > 0 {
                found.insert((file.clone(), rule.to_string()), n);
            }
        }
    }
    found
}

fn read_baseline(path: &Path) -> BTreeMap<(String, String), usize> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| {
            let mut parts = l.split_whitespace();
            let file = parts.next().unwrap().to_string();
            let rule = parts.next().unwrap().to_string();
            let n = parts.next().unwrap().parse().unwrap();
            ((file, rule), n)
        })
        .collect()
}

fn write_baseline(path: &Path, found: &BTreeMap<(String, String), usize>) {
    let mut out = String::from(
        "# Hand-written markup that a component covers, per page and rule (tests/ui/lint.rs).\n\
         # A count may only fall: migrate a page to the component, then lower its line.\n",
    );
    for ((file, rule), n) in found {
        out.push_str(&format!("{file} {rule} {n}\n"));
    }
    std::fs::write(path, out).unwrap();
}

#[test]
fn pages_use_components_instead_of_their_markup() {
    let path = baseline_path();
    let baseline = read_baseline(&path);
    let found = counts();
    let mut rose = Vec::new();
    let mut fell = Vec::new();
    for (key, n) in &found {
        let allowed = baseline.get(key).copied().unwrap_or(0);
        if *n > allowed {
            let fix = RULES.iter().find(|r| r.0 == key.1).unwrap().2;
            rose.push(format!(
                "{} {}: {n} (allowed {allowed}); use {fix}",
                key.0, key.1
            ));
        }
    }
    for (key, allowed) in &baseline {
        let n = found.get(key).copied().unwrap_or(0);
        if n < *allowed {
            fell.push(format!("{} {}: {allowed} -> {n}", key.0, key.1));
        }
    }
    assert!(
        rose.is_empty(),
        "pages hand-write markup a component covers:\n{}",
        rose.join("\n")
    );
    if !fell.is_empty() {
        if std::env::var("AXL_LINT_BASELINE").as_deref() == Ok("update") {
            write_baseline(&path, &found);
        } else {
            panic!(
                "the ratchet only turns one way; lower these in {} (or run with \
                 AXL_LINT_BASELINE=update):\n{}",
                path.display(),
                fell.join("\n")
            );
        }
    }
}

/// The CSRF field and the project pill are migrated everywhere: no page may bring them back.
#[test]
fn csrf_fields_and_pills_are_fully_migrated() {
    let baseline = read_baseline(&baseline_path());
    for rule in ["csrf", "pill"] {
        let left: Vec<_> = baseline.keys().filter(|k| k.1 == rule).collect();
        assert!(
            left.is_empty(),
            "{rule} is migrated; no baseline entries: {left:?}"
        );
    }
}

/// Every POST form in every template (components included) carries the CSRF component.
/// Only the sign-in form, which has no session yet, is exempt.
#[test]
fn every_post_form_carries_the_csrf_component() {
    let mut files: Vec<(String, String)> = pages();
    for e in std::fs::read_dir(root().join("templates/components")).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|x| x == "html") {
            files.push((
                format!("components/{}", p.file_name().unwrap().to_string_lossy()),
                std::fs::read_to_string(&p).unwrap(),
            ));
        }
    }
    let mut missing = Vec::new();
    let mut seen = 0;
    for (file, body) in &files {
        let mut rest = body.as_str();
        while let Some(at) = rest.find("<form") {
            let form = &rest[at..];
            let open_end = form.find('>').unwrap();
            let open = &form[..open_end];
            let end = form.find("</form>").unwrap_or(form.len());
            let inner = &form[..end];
            rest = &form[open_end..];
            if !open.contains(r#"method="post""#) || open.contains(r#"action="/ui/login""#) {
                continue;
            }
            seen += 1;
            if !inner.contains("ui::csrf(") {
                missing.push(format!("{file}: {open}>"));
            }
        }
    }
    assert!(seen > 80, "found only {seen} POST forms");
    assert!(
        missing.is_empty(),
        "POST forms without ui::csrf:\n{}",
        missing.join("\n")
    );
}

/// Top-level rules of a stylesheet as `(at-rule context, selector)` with their line, so a
/// selector written twice in the same context shows up (the `.hint` and `.notice` drift).
fn css_rules(css: &str) -> Vec<((String, String), usize)> {
    let mut out = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut buf = String::new();
    let mut line = 1;
    let mut chars = css.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            let mut prev = ' ';
            for c in chars.by_ref() {
                if c == '\n' {
                    line += 1;
                }
                if prev == '*' && c == '/' {
                    break;
                }
                prev = c;
            }
            continue;
        }
        match c {
            '\n' => {
                line += 1;
                buf.push(' ');
            }
            '{' => {
                let sel = buf.split_whitespace().collect::<Vec<_>>().join(" ");
                let in_rules_only = stack.iter().all(|s| s.starts_with('@'));
                if in_rules_only && !sel.starts_with('@') {
                    out.push(((stack.join(" | "), sel.clone()), line));
                }
                stack.push(sel);
                buf.clear();
            }
            '}' => {
                stack.pop();
                buf.clear();
            }
            ';' => buf.clear(),
            _ => buf.push(c),
        }
    }
    out
}

#[test]
fn no_css_selector_is_defined_twice() {
    let css = std::fs::read_to_string(root().join("static/app.css")).unwrap();
    let mut seen: BTreeMap<(String, String), Vec<usize>> = BTreeMap::new();
    for (key, line) in css_rules(&css) {
        seen.entry(key).or_default().push(line);
    }
    assert!(seen.len() > 300, "parsed only {} rules", seen.len());
    let twice: Vec<String> = seen
        .iter()
        .filter(|(_, lines)| lines.len() > 1)
        .map(|((ctx, sel), lines)| format!("{sel} [{ctx}] at lines {lines:?}"))
        .collect();
    assert!(
        twice.is_empty(),
        "selectors defined twice in app.css:\n{}",
        twice.join("\n")
    );
}

#[test]
fn the_css_lint_catches_a_twin() {
    let twins = ".hint { color: red; }\n@media (max-width: 1px) { .hint { color: blue; } }\n.hint { margin: 0; }\n";
    let rules = css_rules(twins);
    let hints: Vec<_> = rules
        .iter()
        .filter(|((ctx, s), _)| s == ".hint" && ctx.is_empty())
        .collect();
    assert_eq!(hints.len(), 2, "{rules:?}");
}
