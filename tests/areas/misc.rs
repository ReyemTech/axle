//! The `misc` integration test binary: one module per file under `tests/`, named
//! after the file, so `tests/<file>.rs`'s tests run as `<file>::…`. The list is
//! `scripts/ci/test-units.sh`'s source; `misc`'s `every_test_file_is_in_an_area` checks it.

#[macro_use]
#[allow(unused_macros)]
#[path = "../common/mod.rs"]
mod common;

#[path = "../bench_stats.rs"]
mod bench_stats;
#[path = "../bench_ui.rs"]
mod bench_ui;
#[path = "../http_openapi_snapshot.rs"]
mod http_openapi_snapshot;
#[path = "../mcp_catalog.rs"]
mod mcp_catalog;
#[path = "../untrusted_lint.rs"]
mod untrusted_lint;

/// Every `tests/<unit>.rs` and `tests/<unit>/main.rs` is a module of exactly one area binary,
/// and every area root is a `[[test]]` in Cargo.toml: with `autotests = false` a file no
/// root declares would silently never run.
#[test]
fn every_test_file_is_in_an_area() {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::Path;

    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let tests = root.join("tests");
    let manifest = fs::read_to_string(root.join("Cargo.toml")).unwrap();

    let mut roots = vec![tests.join("ui/main.rs")];
    for entry in fs::read_dir(tests.join("areas")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        assert!(
            manifest.contains(&format!("path = \"tests/areas/{name}\"")),
            "tests/areas/{name} is not a [[test]] in Cargo.toml"
        );
        roots.push(path);
    }

    let mut declared: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for file in &roots {
        let text = fs::read_to_string(file).unwrap();
        for line in text.lines() {
            let Some(path) = line
                .strip_prefix("#[path = \"../")
                .and_then(|l| l.strip_suffix("\"]"))
            else {
                continue;
            };
            let unit = path
                .strip_suffix("/main.rs")
                .or_else(|| path.strip_suffix(".rs").filter(|p| !p.contains('/')));
            if let Some(unit) = unit {
                declared
                    .entry(unit.to_owned())
                    .or_default()
                    .push(file.display().to_string());
            }
        }
    }

    let mut missing = Vec::new();
    for entry in fs::read_dir(&tests).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        let unit = if path.is_dir() {
            if name == "ui" || !path.join("main.rs").exists() {
                continue;
            }
            name
        } else if let Some(stem) = name.strip_suffix(".rs") {
            stem.to_owned()
        } else {
            continue;
        };
        match declared.get(&unit).map(Vec::len) {
            Some(1) => {}
            Some(_) => panic!(
                "{unit} is declared by more than one area: {:?}",
                declared[&unit]
            ),
            None => missing.push(unit),
        }
    }
    assert!(
        missing.is_empty(),
        "test files no area binary declares (add `#[path = \"../<file>.rs\"] mod <file>;` to a \
         tests/areas/<area>.rs): {missing:?}"
    );
}

/// The operator API's handlers call services, never the classic UI's helpers: each
/// `crate::ui::` use under `src/http/operator/` fails unless it is one of the Needs-you card
/// builder's entry points, which have not moved to a service yet.
#[test]
fn operator_handlers_never_use_ui() {
    // shortcut: the Needs-you card builder is still UI code; drop these once it is a service.
    const NOT_MOVED_YET: [&str; 7] = [
        // Not a helper: the `/ui/api` event stream checks the UI session cookie it is
        // authenticated by, and session handling belongs to the UI.
        "crate::ui::still_live",
        "crate::ui::views::UiError",
        "crate::ui::needs::shown",
        "crate::ui::needs::Need::",
        "crate::ui::needs::Class::",
        "crate::ui::actions::hide_card",
        "crate::ui::actions::unhide_card",
    ];
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/http/operator");
    let mut found = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        let text = std::fs::read_to_string(&path).unwrap();
        for (n, line) in text.lines().enumerate() {
            let mut rest = line;
            while let Some(at) = rest.find("crate::ui::") {
                rest = &rest[at..];
                if !NOT_MOVED_YET.iter().any(|ok| rest.starts_with(ok)) {
                    found.push(format!("{}:{}: {}", path.display(), n + 1, line.trim()));
                }
                rest = &rest["crate::ui::".len()..];
            }
        }
    }
    assert!(
        found.is_empty(),
        "operator handlers use src/ui helpers; move them into src/service/:\n{}",
        found.join("\n")
    );
}
