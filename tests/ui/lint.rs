//! Lints over the templates and the stylesheet (spec §B.5).
//!
//! - **Components only.** A page (any `templates/*.html`, not `templates/components/`) must
//!   not hand-write markup a component covers. Every page is migrated, so the rule is
//!   absolute: no baseline, no exception.
//! - **CSRF.** Every `<form method="post">` in a template carries the CSRF component.
//! - **CSS twins.** No selector is defined twice in the same context of `static/app.css`.

use std::collections::BTreeMap;
use std::path::PathBuf;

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

#[test]
fn pages_use_components_instead_of_their_markup() {
    let found = counts();
    let hand_written: Vec<String> = found
        .iter()
        .map(|((file, rule), n)| {
            let fix = RULES.iter().find(|r| r.0 == rule).unwrap().2;
            format!("{file} {rule}: {n}; use {fix}")
        })
        .collect();
    assert!(
        hand_written.is_empty(),
        "pages hand-write markup a component covers:\n{}",
        hand_written.join("\n")
    );
}

/// The lint reads real pages: a page that hand-writes a state mark is caught.
#[test]
fn the_component_lint_catches_hand_written_markup() {
    let page = r#"<p><span class="aspect" data-aspect="open"></span>open</p>"#;
    let caught: Vec<&str> = RULES
        .iter()
        .filter(|(_, needle, _)| page.contains(needle))
        .map(|r| r.0)
        .collect();
    assert_eq!(caught, ["aspect"]);
    assert!(pages().len() > 30, "found only {} pages", pages().len());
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
    // Confirm dialogs hold their forms in components/confirm.html, once for every page.
    assert!(seen > 60, "found only {seen} POST forms");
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
