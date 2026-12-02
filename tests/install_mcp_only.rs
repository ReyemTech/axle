//! Installers for the MCP-only, pull-only harnesses: Qwen Code, Goose, DeepSeek Harness.
//! Each: install into an empty home, install into a hand-edited config, a re-run changing
//! nothing, uninstall restoring the bytes, the cases it must hand back to the user, and
//! detection.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use axle::install::{EditError, Harness, Manifest, Plan, apply, deepseek, goose, qwen};
use time::macros::datetime;

const AXL: &str = "/opt/axl/bin/axl";
const START: &str = "# >>> axle >>>";
const END: &str = "# <<< axle <<<";

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let mut bytes = [0u8; 8];
        getrandom::fill(&mut bytes).unwrap();
        let suffix: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let dir = std::env::temp_dir().join(format!("axl-mcponly-{suffix}"));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
    fn write(&self, rel: &str, text: &str) {
        let p = self.0.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.0.join(rel)).unwrap()
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Every regular file under `root` (backups skipped), relative path -> text.
fn tree(root: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd {
            let e = e.unwrap();
            let name = e.file_name().into_string().unwrap();
            if name.contains(".axl-backup-") {
                continue;
            }
            if e.file_type().unwrap().is_dir() {
                walk(root, &e.path(), out);
            } else {
                let rel = e.path().strip_prefix(root).unwrap().display().to_string();
                out.insert(rel, std::fs::read_to_string(e.path()).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn backups(root: &Path) -> usize {
    fn count(dir: &Path) -> usize {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return 0;
        };
        rd.map(|e| e.unwrap())
            .map(|e| {
                if e.file_type().unwrap().is_dir() {
                    count(&e.path())
                } else {
                    usize::from(e.file_name().to_string_lossy().contains(".axl-backup-"))
                }
            })
            .sum()
    }
    count(root)
}

/// One harness under test: how to plan its install and uninstall.
#[derive(Clone, Copy)]
struct Kind {
    plan_install: fn(&Path, &Path, &Manifest) -> Result<Plan, EditError>,
    plan_uninstall: fn(&Path, &Manifest) -> Result<Plan, EditError>,
    entries: fn(&Path, &Path, &Manifest) -> Vec<axle::install::ManifestEntry>,
}

fn qwen_kind() -> Kind {
    Kind {
        plan_install: |h, a, m| qwen::plan_install(h, a, m).map(|r| r.0),
        plan_uninstall: qwen::plan_uninstall,
        entries: |h, a, m| qwen::plan_install(h, a, m).unwrap().1,
    }
}

fn goose_kind() -> Kind {
    Kind {
        plan_install: |h, a, m| goose::plan_install(h, a, m).map(|r| r.0),
        plan_uninstall: goose::plan_uninstall,
        entries: |h, a, m| goose::plan_install(h, a, m).unwrap().1,
    }
}

/// DeepSeek under `<home>/.dsh` (no `$DSH_HOME` involved, so tests stay parallel-safe).
fn deepseek_kind() -> Kind {
    Kind {
        plan_install: |h, a, m| deepseek::plan_install_in(&h.join(".dsh"), a, m).map(|r| r.0),
        plan_uninstall: deepseek::plan_uninstall,
        entries: |h, a, m| deepseek::plan_install_in(&h.join(".dsh"), a, m).unwrap().1,
    }
}

fn install(k: Kind, home: &Path, manifest: &mut Manifest) -> Result<Plan, EditError> {
    let plan = (k.plan_install)(home, Path::new(AXL), manifest)?;
    let entries = (k.entries)(home, Path::new(AXL), manifest);
    apply(&plan, datetime!(2026-11-30 12:00:00 UTC)).unwrap();
    for e in entries {
        manifest.record(e);
    }
    Ok(plan)
}

fn uninstall(k: Kind, home: &Path, manifest: &Manifest) {
    let plan = (k.plan_uninstall)(home, manifest).unwrap();
    apply(&plan, datetime!(2026-11-30 12:30:00 UTC)).unwrap();
}

fn changes(plan: &Plan) -> bool {
    plan.edits.iter().any(|e| e.before != e.after)
}

/// Install, install again (changes nothing), uninstall: the home is as it started.
fn round_trip(k: Kind, files: &[(&str, &str)], expect_created: &[&str]) -> Temp {
    let home = Temp::new();
    for (rel, text) in files {
        home.write(rel, text);
    }
    let start = tree(home.path());
    let mut m = Manifest::default();
    install(k, home.path(), &mut m).unwrap();
    let installed = tree(home.path());
    for rel in expect_created {
        assert!(installed.contains_key(*rel), "missing {rel}: {installed:?}");
    }
    let again = install(k, home.path(), &mut m).unwrap();
    assert!(!changes(&again), "re-run changed something");
    assert_eq!(tree(home.path()), installed, "re-run rewrote a file");
    assert_eq!(
        backups(home.path()),
        files.len(),
        "one backup per existing file"
    );
    uninstall(k, home.path(), &m);
    assert_eq!(tree(home.path()), start, "uninstall did not restore");
    home
}

fn block_of(text: &str) -> &str {
    let s = text.find(START).expect("start marker");
    let e = text.find(END).expect("end marker") + END.len();
    &text[s..e]
}

// ---- Qwen Code ----

#[test]
fn install_qwen_round_trip() {
    let home = Temp::new();
    let mut m = Manifest::default();
    install(qwen_kind(), home.path(), &mut m).unwrap();
    let v: serde_json::Value = serde_json::from_str(&home.read(".qwen/settings.json")).unwrap();
    assert_eq!(
        v["mcpServers"]["axle"],
        serde_json::json!({"command": AXL, "args": ["bridge", "--harness", "qwen"]})
    );
    let md = home.read(".qwen/QWEN.md");
    assert!(md.starts_with(START) && md.contains(axle::install::INSTRUCTIONS));
    assert!(!home.read(".qwen/settings.json").contains("token"));
    drop(home);

    round_trip(qwen_kind(), &[], &[".qwen/settings.json", ".qwen/QWEN.md"]);
}

#[test]
fn qwen_keeps_comments_and_other_servers() {
    let settings = "// my qwen\n{\n  \"theme\": \"dark\", // keep\n  \"mcpServers\": {\n    \"docs\": { \"command\": \"docs-mcp\" }\n  },\n  \"tail\": 1\n}\n";
    let home = round_trip(
        qwen_kind(),
        &[
            (".qwen/settings.json", settings),
            (".qwen/QWEN.md", "# mine\n\nhello\n"),
        ],
        &[],
    );
    assert_eq!(home.read(".qwen/settings.json"), settings);
    let mut m = Manifest::default();
    install(qwen_kind(), home.path(), &mut m).unwrap();
    let text = home.read(".qwen/settings.json");
    for kept in ["// my qwen", "// keep", "\"docs-mcp\"", "\"tail\": 1"] {
        assert!(text.contains(kept), "lost {kept}\n{text}");
    }
    assert!(text.contains("\"axle\""));
}

#[test]
fn qwen_adopts_a_handmade_entry_and_needs_manual_for_bad_shapes() {
    let home = Temp::new();
    home.write(
        ".qwen/settings.json",
        "{\"mcpServers\":{\"axle\":{\"command\":\"axl\",\"args\":[\"bridge\"],\"env\":{\"X\":\"1\"}}}}\n",
    );
    let mut m = Manifest::default();
    let plan = install(qwen_kind(), home.path(), &mut m).unwrap();
    assert!(plan.notes.iter().any(|n| n.contains("env")));
    let v: serde_json::Value = serde_json::from_str(&home.read(".qwen/settings.json")).unwrap();
    assert_eq!(v["mcpServers"]["axle"]["args"][2], "qwen");

    let bad = Temp::new();
    bad.write(".qwen/settings.json", "{\"mcpServers\": []}\n");
    let err = install(qwen_kind(), bad.path(), &mut Manifest::default()).unwrap_err();
    assert!(matches!(err, EditError::NeedsManual { .. }));
    assert_eq!(bad.read(".qwen/settings.json"), "{\"mcpServers\": []}\n");
}

// ---- Goose ----

#[test]
fn install_goose_round_trip_keeps_comments() {
    let home = Temp::new();
    let mut m = Manifest::default();
    install(goose_kind(), home.path(), &mut m).unwrap();
    let cfg = home.read(".config/goose/config.yaml");
    assert!(cfg.starts_with(&format!("extensions:\n  {START}\n  axle:\n")));
    assert!(cfg.trim_end().ends_with(&format!("  {END}")));
    for line in [
        "    type: stdio",
        "    cmd: /opt/axl/bin/axl",
        "      - --harness",
        "      - goose",
    ] {
        assert!(cfg.contains(line), "missing {line:?}\n{cfg}");
    }
    assert!(!cfg.contains("token"));
    assert!(home.read(".config/goose/.goosehints").starts_with(START));
    drop(home);

    // No extensions key: a block that carries its own.
    round_trip(
        goose_kind(),
        &[(
            ".config/goose/config.yaml",
            "# my goose\nGOOSE_PROVIDER: openai\n",
        )],
        &[],
    );
    // Existing extensions: the block goes under it, comments and siblings stay.
    let cfg = "# top comment\nGOOSE_MODEL: gpt\nextensions:\n  # docs\n  developer:\n    enabled: true\n    type: builtin\nGOOSE_MODE: auto\n";
    let home = round_trip(goose_kind(), &[(".config/goose/config.yaml", cfg)], &[]);
    let mut m = Manifest::default();
    install(goose_kind(), home.path(), &mut m).unwrap();
    let after = home.read(".config/goose/config.yaml");
    for kept in [
        "# top comment",
        "# docs",
        "  developer:",
        "GOOSE_MODE: auto",
    ] {
        assert!(after.contains(kept));
    }
    let pos = |s: &str| after.find(s).unwrap();
    assert!(pos("extensions:") < pos(START) && pos(END) < pos("GOOSE_MODE: auto"));
    assert!(
        block_of(&after)
            .lines()
            .nth(1)
            .unwrap()
            .starts_with("  axle:")
    );
}

#[test]
fn goose_hands_back_what_it_cannot_place() {
    for (cfg, why) in [
        ("extensions: {}\n", "block mapping"),
        ("extensions:\n  axle:\n    type: stdio\n", "did not write"),
        ("extensions: ~\n", "block mapping"),
    ] {
        let home = Temp::new();
        home.write(".config/goose/config.yaml", cfg);
        let err = install(goose_kind(), home.path(), &mut Manifest::default()).unwrap_err();
        match err {
            EditError::NeedsManual {
                reason, snippet, ..
            } => {
                assert!(reason.contains(why), "{reason}");
                assert!(snippet.starts_with("extensions:\n  axle:"));
            }
            e => panic!("{e}"),
        }
        assert_eq!(home.read(".config/goose/config.yaml"), cfg);
    }
    let home = Temp::new();
    home.write(
        ".config/goose/config.yaml",
        &format!("a: 1\n{START}\nextensions:\n"),
    );
    assert!(install(goose_kind(), home.path(), &mut Manifest::default()).is_err());
}

#[test]
fn goose_updates_the_block_when_axl_moves() {
    let home = Temp::new();
    let mut m = Manifest::default();
    install(goose_kind(), home.path(), &mut m).unwrap();
    let plan = (goose_kind().plan_install)(home.path(), Path::new("/new/axl"), &m).unwrap();
    apply(&plan, datetime!(2026-11-30 13:00:00 UTC)).unwrap();
    let cfg = home.read(".config/goose/config.yaml");
    assert!(cfg.contains("cmd: /new/axl") && !cfg.contains("/opt/axl"));
    assert_eq!(cfg.matches(START).count(), 1);
}

// ---- DeepSeek ----

#[test]
fn install_deepseek_keeps_other_patches() {
    let patches = "# my patches\n- insert:\n    - id: mine\n      name: other\n      config:\n        cwd: !!js process.cwd()\n- remove: [thing]  # note\n";
    let home = round_trip(
        deepseek_kind(),
        &[
            (".dsh/cordis.patch.yml", patches),
            (".dsh/AGENTS.md", "# rules\n"),
        ],
        &[],
    );
    assert_eq!(home.read(".dsh/cordis.patch.yml"), patches);
    let mut m = Manifest::default();
    install(deepseek_kind(), home.path(), &mut m).unwrap();
    let after = home.read(".dsh/cordis.patch.yml");
    assert!(after.starts_with(patches));
    let block = block_of(&after);
    for line in [
        "- insert:",
        "    - id: axle-mcp",
        "      name: '@deepseek-ai/dsh-mcp-client'",
        "        serverName: axle",
        "        command: /opt/axl/bin/axl",
        "          - deepseek",
    ] {
        assert!(block.contains(line), "missing {line:?}\n{block}");
    }
}

#[test]
fn install_deepseek_empty_home_creates_both_files() {
    let home = Temp::new();
    let mut m = Manifest::default();
    install(deepseek_kind(), home.path(), &mut m).unwrap();
    assert!(home.read(".dsh/cordis.patch.yml").starts_with(START));
    assert!(home.read(".dsh/AGENTS.md").starts_with(START));
    uninstall(deepseek_kind(), home.path(), &m);
    assert!(tree(home.path()).is_empty());
}

#[test]
fn install_deepseek_never_evaluates_js() {
    // The expression is carried through byte for byte, including a hostile one.
    let patches = "- insert:\n    - config:\n        cwd: !!js require('fs').writeFileSync('/tmp/axl-pwned', 'x')\n";
    let home = Temp::new();
    home.write(".dsh/cordis.patch.yml", patches);
    install(deepseek_kind(), home.path(), &mut Manifest::default()).unwrap();
    assert!(home.read(".dsh/cordis.patch.yml").starts_with(patches));
    assert!(!Path::new("/tmp/axl-pwned").exists());
}

#[test]
fn deepseek_hands_back_what_it_cannot_edit() {
    for (cfg, why) in [
        ("key: value\n", "block list"),
        ("[a, b]\n", "block list"),
        ("  - indented\n", "block list"),
        ("- insert: []\n---\n- more: 1\n", "document markers"),
        ("- id: axle-mcp\n", "did not write"),
    ] {
        let home = Temp::new();
        home.write(".dsh/cordis.patch.yml", cfg);
        let err = install(deepseek_kind(), home.path(), &mut Manifest::default()).unwrap_err();
        match err {
            EditError::NeedsManual { reason, .. } => assert!(reason.contains(why), "{reason}"),
            e => panic!("{e}"),
        }
        assert_eq!(home.read(".dsh/cordis.patch.yml"), cfg);
    }
}

#[test]
fn deepseek_home_follows_dsh_home() {
    let home = Path::new("/h");
    assert_eq!(deepseek::dsh_home(home, None), Path::new("/h/.dsh"));
    assert_eq!(deepseek::dsh_home(home, Some("  ")), Path::new("/h/.dsh"));
    assert_eq!(deepseek::dsh_home(home, Some("~")), Path::new("/h"));
    assert_eq!(deepseek::dsh_home(home, Some("~/dsh")), Path::new("/h/dsh"));
    assert_eq!(
        deepseek::dsh_home(home, Some("/opt/dsh")),
        Path::new("/opt/dsh")
    );
}

#[test]
fn deepseek_uninstall_follows_the_manifest_after_dsh_home_changes() {
    let home = Temp::new();
    let mut m = Manifest::default();
    install(deepseek_kind(), home.path(), &mut m).unwrap();
    // The manifest names the files; uninstall does not recompute the directory.
    uninstall(deepseek_kind(), Path::new("/somewhere/else"), &m);
    assert!(tree(home.path()).is_empty());
}

// ---- Detection and delivery ----

#[test]
fn detect_new_harnesses() {
    let home = Temp::new();
    let none = Some(std::ffi::OsStr::new(""));
    for h in [Harness::Qwen, Harness::Goose, Harness::Deepseek] {
        assert!(!h.detect_with(home.path(), none, None), "{}", h.name());
    }
    home.write(".qwen/settings.json", "{}");
    home.write(".config/goose/config.yaml", "");
    home.write(".dsh/cordis.patch.yml", "");
    for h in [Harness::Qwen, Harness::Goose, Harness::Deepseek] {
        assert!(h.detect_with(home.path(), none, None), "{}", h.name());
    }
    // DeepSeek's directory follows DSH_HOME.
    let other = Temp::new();
    assert!(!Harness::Deepseek.detect_with(other.path(), none, Some("~/nope")));
    other.write("custom/x", "");
    assert!(Harness::Deepseek.detect_with(other.path(), none, Some("~/custom")));
}

#[test]
fn detect_by_binary_on_path() {
    use std::os::unix::fs::PermissionsExt;
    let home = Temp::new();
    let bin = Temp::new();
    for name in ["qwen", "goose", "dsh"] {
        bin.write(name, "#!/bin/sh\n");
        std::fs::set_permissions(
            bin.path().join(name),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
    let path = std::env::join_paths([bin.path()]).unwrap();
    for h in [Harness::Qwen, Harness::Goose, Harness::Deepseek] {
        assert!(
            h.detect_with(home.path(), Some(&path), None),
            "{}",
            h.name()
        );
    }
}

#[test]
fn status_pull_only_rows() {
    for h in [Harness::Qwen, Harness::Goose, Harness::Deepseek] {
        assert!(h.pull_only(), "{}", h.name());
    }
    for h in [Harness::ClaudeCode, Harness::Codex, Harness::Opencode] {
        assert!(!h.pull_only(), "{}", h.name());
    }
}

#[test]
fn deepseek_bridge_is_pull_only() {
    // The configured bridge names its harness (that is the `X-Axl-Harness` label), and
    // the install adds no hook or receiver: nothing in the config can wake the process.
    let home = Temp::new();
    install(deepseek_kind(), home.path(), &mut Manifest::default()).unwrap();
    let cfg = home.read(".dsh/cordis.patch.yml");
    assert!(cfg.contains("- bridge\n          - --harness\n          - deepseek\n"));
    assert!(!cfg.contains("hook") && !cfg.contains("watch"));
}

#[test]
fn goose_keeps_extensions_the_user_adds_after_install() {
    let original = "# my goose\nGOOSE_MODE: auto\n";
    let home = Temp::new();
    home.write(".config/goose/config.yaml", original);
    let mut m = Manifest::default();
    install(goose_kind(), home.path(), &mut m).unwrap();
    // The `extensions:` key sits outside the markers.
    let cfg = home.read(".config/goose/config.yaml");
    assert!(cfg.find("extensions:").unwrap() < cfg.find(START).unwrap());

    // The user adds a sibling extension after the managed block.
    let mut edited = cfg.clone();
    edited.push_str("  mine:\n    type: stdio\n    cmd: mine\n");
    home.write(".config/goose/config.yaml", &edited);

    // A re-run (and a moved axl) leaves it alone.
    let plan = (goose_kind().plan_install)(home.path(), Path::new("/new/axl"), &m).unwrap();
    apply(&plan, datetime!(2026-11-30 13:00:00 UTC)).unwrap();
    let after = home.read(".config/goose/config.yaml");
    assert!(after.contains("  mine:\n    type: stdio\n    cmd: mine\n"));
    assert!(after.contains("cmd: /new/axl"));

    // Uninstall removes only the block; `extensions:` stays because it is not empty.
    uninstall(goose_kind(), home.path(), &m);
    let left = home.read(".config/goose/config.yaml");
    assert_eq!(
        left,
        format!("{original}\nextensions:\n  mine:\n    type: stdio\n    cmd: mine\n")
    );
    assert!(!left.contains(START) && !left.contains("axle"));
}

#[test]
fn goose_uninstall_removes_the_extensions_key_it_created() {
    for original in ["", "a: 1\n", "# c\nb: 2\n\nc: 3\n"] {
        let home = Temp::new();
        if !original.is_empty() {
            home.write(".config/goose/config.yaml", original);
        }
        let mut m = Manifest::default();
        install(goose_kind(), home.path(), &mut m).unwrap();
        // A second run keeps the record that axl made the key.
        install(goose_kind(), home.path(), &mut m).unwrap();
        uninstall(goose_kind(), home.path(), &m);
        let cfg = std::fs::read_to_string(home.path().join(".config/goose/config.yaml"));
        match (original.is_empty(), cfg) {
            (true, Err(_)) => {}
            (false, Ok(t)) => assert_eq!(t, original),
            (_, other) => panic!("unexpected {other:?}"),
        }
    }
}

#[test]
fn goose_does_not_remove_an_extensions_key_the_user_owned() {
    let original = "extensions:\n  developer:\n    type: builtin\n";
    let home = Temp::new();
    home.write(".config/goose/config.yaml", original);
    let mut m = Manifest::default();
    install(goose_kind(), home.path(), &mut m).unwrap();
    uninstall(goose_kind(), home.path(), &m);
    assert_eq!(home.read(".config/goose/config.yaml"), original);
}

#[test]
fn goose_recognises_quoted_extensions_keys() {
    for key in ["\"extensions\"", "'extensions'"] {
        let original = format!("A: 1\n{key}:\n  developer:\n    type: builtin\nB: 2\n");
        let home = Temp::new();
        home.write(".config/goose/config.yaml", &original);
        let mut m = Manifest::default();
        install(goose_kind(), home.path(), &mut m).unwrap();
        let cfg = home.read(".config/goose/config.yaml");
        assert_eq!(cfg.matches("extensions").count(), 1, "{cfg}");
        assert!(cfg.contains("  developer:") && cfg.contains("B: 2"));
        let pos = |s: &str| cfg.find(s).unwrap();
        assert!(pos(key) < pos(START) && pos(END) < pos("B: 2"));
        // Idempotent, and uninstall restores the original.
        let again = install(goose_kind(), home.path(), &mut m).unwrap();
        assert!(!changes(&again));
        uninstall(goose_kind(), home.path(), &m);
        assert_eq!(home.read(".config/goose/config.yaml"), original);
    }
}

#[test]
fn goose_hands_back_unparseable_extensions_forms() {
    for cfg in [
        "extensions: {developer: {type: builtin}}\n",
        "{extensions: {}}\n",
        "\"extensions\": {}\n",
        "extensions: &ext\n  a: 1\n",
        "&x extensions:\n  a: 1\n",
        "? extensions\n: {}\n",
        "extensions:\n  a: 1\nextensions:\n  b: 2\n",
    ] {
        let home = Temp::new();
        home.write(".config/goose/config.yaml", cfg);
        let err = install(goose_kind(), home.path(), &mut Manifest::default()).unwrap_err();
        assert!(matches!(err, EditError::NeedsManual { .. }), "{cfg:?}");
        assert_eq!(home.read(".config/goose/config.yaml"), cfg);
    }
}

#[test]
fn goose_inserts_extension_before_a_trailing_document_marker() {
    for (original, marker, before_marker) in [
        ("A: 1\n...\n", "...", true),
        ("A: 1\n... \n", "... \n", true),
        ("---\nA: 1\n", "---", false),
        ("--- \nA: 1\n", "--- \n", false),
    ] {
        let home = Temp::new();
        home.write(".config/goose/config.yaml", original);
        let mut manifest = Manifest::default();

        install(goose_kind(), home.path(), &mut manifest).unwrap();

        let config = home.read(".config/goose/config.yaml");
        let marker_at = config.find(marker).unwrap();
        let block_at = config.find(START).unwrap();
        assert_eq!(block_at < marker_at, before_marker, "{config}");
        assert_eq!(config.matches("extensions:").count(), 1, "{config}");

        uninstall(goose_kind(), home.path(), &manifest);
        assert_eq!(home.read(".config/goose/config.yaml"), original);
    }
}

#[test]
fn goose_does_not_treat_indented_scalar_content_as_document_markers() {
    let original = "A: |\n  ...\n  ---\nB: 1\n";
    let home = Temp::new();
    home.write(".config/goose/config.yaml", original);
    let mut manifest = Manifest::default();

    install(goose_kind(), home.path(), &mut manifest).unwrap();

    let config = home.read(".config/goose/config.yaml");
    assert!(config.starts_with(original), "{config}");
    assert_eq!(config.matches("extensions:").count(), 1, "{config}");

    uninstall(goose_kind(), home.path(), &manifest);
    assert_eq!(home.read(".config/goose/config.yaml"), original);
}

#[test]
fn goose_hands_back_a_flow_root_after_document_start() {
    for original in ["---\n{A: 1}\n", "--- \n{A: 1}\n"] {
        let home = Temp::new();
        home.write(".config/goose/config.yaml", original);

        let error = install(goose_kind(), home.path(), &mut Manifest::default()).unwrap_err();

        assert!(matches!(error, EditError::NeedsManual { .. }));
        assert_eq!(home.read(".config/goose/config.yaml"), original);
    }
}

#[test]
fn goose_hands_back_a_flow_root_with_node_properties() {
    for original in [
        "---\n!!map {GOOSE_PROVIDER: openai}\n",
        "---\n&config {GOOSE_PROVIDER: openai}\n",
    ] {
        let home = Temp::new();
        home.write(".config/goose/config.yaml", original);

        let error = install(goose_kind(), home.path(), &mut Manifest::default()).unwrap_err();

        assert!(matches!(error, EditError::NeedsManual { .. }));
        assert_eq!(home.read(".config/goose/config.yaml"), original);
    }
}

#[test]
fn goose_hands_back_an_indented_root_after_document_start() {
    for original in [
        "---\n  GOOSE_PROVIDER: openai\n",
        "---\n# config\n  GOOSE_PROVIDER: openai\n",
    ] {
        let home = Temp::new();
        home.write(".config/goose/config.yaml", original);

        let error = install(goose_kind(), home.path(), &mut Manifest::default()).unwrap_err();

        assert!(matches!(error, EditError::NeedsManual { .. }));
        assert_eq!(home.read(".config/goose/config.yaml"), original);
    }
}

#[test]
fn goose_hands_back_multiple_yaml_documents() {
    let original = "---\nA: 1\n---\nB: 2\n";
    let home = Temp::new();
    home.write(".config/goose/config.yaml", original);

    let error = install(goose_kind(), home.path(), &mut Manifest::default()).unwrap_err();

    assert!(matches!(error, EditError::NeedsManual { .. }));
    assert_eq!(home.read(".config/goose/config.yaml"), original);
}

#[test]
fn goose_keeps_extensions_when_a_comment_precedes_a_sibling() {
    let original = "A: 1\n";
    let home = Temp::new();
    home.write(".config/goose/config.yaml", original);
    let mut m = Manifest::default();
    install(goose_kind(), home.path(), &mut m).unwrap();
    // The user puts a column-0 comment and a sibling after the block.
    let mut edited = home.read(".config/goose/config.yaml");
    edited.push_str("# note\n  mine:\n    type: stdio\n");
    home.write(".config/goose/config.yaml", &edited);
    uninstall(goose_kind(), home.path(), &m);
    assert_eq!(
        home.read(".config/goose/config.yaml"),
        "A: 1\n\nextensions:\n# note\n  mine:\n    type: stdio\n"
    );
}

#[test]
fn goose_removes_the_created_key_despite_trailing_comments() {
    let original = "A: 1\n# about b\nB: 2\n";
    let home = Temp::new();
    home.write(".config/goose/config.yaml", original);
    let mut m = Manifest::default();
    install(goose_kind(), home.path(), &mut m).unwrap();
    // Put the original comment and key after the created block by hand-ordering.
    let cfg = home.read(".config/goose/config.yaml");
    assert!(cfg.starts_with(original));
    uninstall(goose_kind(), home.path(), &m);
    assert_eq!(home.read(".config/goose/config.yaml"), original);
}

/// Indent of the first line containing `needle`.
fn col(text: &str, needle: &str) -> usize {
    let line = text.lines().find(|l| l.contains(needle)).unwrap();
    line.len() - line.trim_start().len()
}

#[test]
fn goose_keeps_the_indent_the_config_already_uses() {
    for unit in [1usize, 3, 4] {
        let pad = " ".repeat(unit);
        let original =
            format!("A: 1\nextensions:\n{pad}developer:\n{pad}{pad}type: builtin\nB: 2\n");
        let home = Temp::new();
        home.write(".config/goose/config.yaml", &original);
        let mut m = Manifest::default();
        install(goose_kind(), home.path(), &mut m).unwrap();
        let cfg = home.read(".config/goose/config.yaml");
        // The managed entry is level with the user's sibling, and so are its markers.
        assert_eq!(col(&cfg, "axle:"), unit, "{cfg}");
        assert_eq!(col(&cfg, "developer:"), unit);
        assert_eq!(col(&cfg, START), unit);
        assert_eq!(col(&cfg, END), unit);
        // Reinstall (and a moved axl) keep the indent and report no drift.
        let again = install(goose_kind(), home.path(), &mut m).unwrap();
        assert!(!changes(&again), "drift at indent {unit}");
        let plan = (goose_kind().plan_install)(home.path(), Path::new("/new/axl"), &m).unwrap();
        apply(&plan, datetime!(2026-11-30 13:00:00 UTC)).unwrap();
        let moved = home.read(".config/goose/config.yaml");
        assert_eq!(col(&moved, "axle:"), unit);
        assert!(moved.contains("cmd: /new/axl"));
        // Uninstall restores the original.
        uninstall(goose_kind(), home.path(), &m);
        assert_eq!(home.read(".config/goose/config.yaml"), original);
    }
}

#[test]
fn goose_hands_back_tabs_and_list_extensions() {
    for cfg in [
        "extensions:\n\tdeveloper:\n\t\ttype: builtin\n",
        "extensions:\n- a\n- b\n",
    ] {
        let home = Temp::new();
        home.write(".config/goose/config.yaml", cfg);
        let err = install(goose_kind(), home.path(), &mut Manifest::default()).unwrap_err();
        assert!(matches!(err, EditError::NeedsManual { .. }), "{cfg:?}");
        assert_eq!(home.read(".config/goose/config.yaml"), cfg);
    }
}

#[test]
fn goose_quotes_awkward_axl_paths() {
    let home = Temp::new();
    let plan = (goose_kind().plan_install)(
        home.path(),
        Path::new("/Users/me x/it's #1/axl"),
        &Manifest::default(),
    )
    .unwrap();
    apply(&plan, datetime!(2026-11-30 13:00:00 UTC)).unwrap();
    let cfg = home.read(".config/goose/config.yaml");
    assert!(cfg.contains("cmd: '/Users/me x/it''s #1/axl'"), "{cfg}");
}
