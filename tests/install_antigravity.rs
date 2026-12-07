use std::path::{Path, PathBuf};

#[path = "common/fake_bin.rs"]
mod fake_bin;

use axle::hook::Harness as HookHarness;
use axle::install::{Harness, INSTRUCTIONS, Manifest, antigravity as installer, apply, gemini};
use serde_json::{Value, json};
use time::macros::datetime;

const AXL: &str = "/opt/axl/bin/axl";

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("axl-agy-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&root).unwrap();
        Self(root)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.0.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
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

fn install(home: &Temp, manifest: &mut Manifest) -> Vec<String> {
    let (plan, entries, adopted) =
        installer::plan_install(home.path(), Path::new(AXL), manifest).unwrap();
    apply(&plan, datetime!(2026-12-06 12:00:00 UTC)).unwrap();
    for entry in entries {
        manifest.record(entry);
    }
    adopted
}

fn uninstall(home: &Temp, manifest: &Manifest) {
    let plan = installer::plan_uninstall(home.path(), manifest).unwrap();
    apply(&plan, datetime!(2026-12-06 12:30:00 UTC)).unwrap();
}

/// JSON with `//` comment lines, as a value.
fn jsonc(text: &str) -> Value {
    let plain: String = text
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    serde_json::from_str(&plain).unwrap()
}

const HOOKS: &str = ".gemini/config/hooks.json";
const MCP: &str = ".gemini/config/mcp_config.json";
const RULE: &str = ".gemini/config/rules/axle.md";

fn handler(arg: &str) -> Value {
    json!([{"type": "command", "command": format!("{AXL} hook {arg} --harness antigravity"), "timeout": 10}])
}

#[test]
fn install_antigravity_round_trip() {
    let home = Temp::new();
    let mcp = r#"{
  // mine
  "mcpServers": {
    "docs": {"command": "docs-mcp"}
  }
}
"#;
    let hooks = r#"{
  // the user's own hooks
  "my-linter-hook": {
    "PostToolUse": [{"matcher": "run_command", "hooks": [{"type": "command", "command": "./lint.sh"}]}]
  },
  "reminder": {"enabled": false, "PreInvocation": [{"type": "command", "command": "./remind.sh"}]}
}
"#;
    let rule = "---\ntrigger: always_on\n---\nKeep this rule.\n";
    home.write(MCP, mcp);
    home.write(HOOKS, hooks);
    home.write(RULE, rule);

    let mut manifest = Manifest::default();
    let adopted = install(&home, &mut manifest);
    assert!(adopted.is_empty(), "{adopted:?}");

    let text = home.read(MCP);
    assert!(text.contains("// mine"), "{text}");
    let parsed = jsonc(&text);
    assert_eq!(parsed["mcpServers"]["docs"]["command"], "docs-mcp");
    assert_eq!(
        parsed["mcpServers"]["axle"],
        json!({"command": AXL, "args": ["bridge", "--harness", "antigravity"]})
    );

    let text = home.read(HOOKS);
    assert!(text.contains("// the user's own hooks"), "{text}");
    let parsed = jsonc(&text);
    // The user's entries are kept as they were.
    let before = jsonc(hooks);
    assert_eq!(parsed["my-linter-hook"], before["my-linter-hook"]);
    assert_eq!(parsed["reminder"], before["reminder"]);
    // One named `axle` entry, handlers directly under each event (no matcher groups).
    assert_eq!(
        parsed["axle"],
        json!({
            "enabled": true,
            "SessionStart": handler("session-start"),
            "PreInvocation": handler("user-prompt-submit"),
            "Stop": handler("stop"),
        })
    );

    let rule_after = home.read(RULE);
    assert!(rule_after.starts_with(rule), "{rule_after}");
    assert!(rule_after.contains("# >>> axle >>>"));
    assert!(rule_after.contains(installer::WATCH_NOTE));

    // A re-run changes nothing.
    let (again, _, _) = installer::plan_install(home.path(), Path::new(AXL), &manifest).unwrap();
    assert!(again.edits.iter().all(|e| e.before == e.after));

    uninstall(&home, &manifest);
    assert_eq!(jsonc(&home.read(MCP)), jsonc(mcp));
    assert!(home.read(MCP).contains("// mine"));
    assert_eq!(jsonc(&home.read(HOOKS)), jsonc(hooks));
    assert!(home.read(HOOKS).contains("// the user's own hooks"));
    assert_eq!(home.read(RULE), rule);
}

#[test]
fn antigravity_uninstall_removes_the_files_it_created() {
    let home = Temp::new();
    let mut manifest = Manifest::default();
    install(&home, &mut manifest);
    let rule = home.read(RULE);
    assert!(rule.starts_with("---\ntrigger: always_on\n---\n"), "{rule}");
    uninstall(&home, &manifest);
    for rel in [MCP, HOOKS, RULE] {
        assert!(!home.path().join(rel).exists(), "{rel} left behind");
    }
}

#[test]
fn antigravity_adopts_hand_made_entries_and_restores_them() {
    let home = Temp::new();
    let mcp = r#"{"mcpServers":{"axle":{"command":"axl","args":["bridge"]}}}"#;
    let hooks = r#"{"axle":{"Stop":[{"type":"command","command":"./mine.sh"}]},"other":{"Stop":[{"command":"./x.sh"}]}}"#;
    home.write(MCP, mcp);
    home.write(HOOKS, hooks);

    let mut manifest = Manifest::default();
    let adopted = install(&home, &mut manifest);
    assert_eq!(adopted.len(), 2, "{adopted:?}");
    let parsed: Value = serde_json::from_str(&home.read(HOOKS)).unwrap();
    assert_eq!(parsed["axle"]["Stop"], handler("stop"));
    assert_eq!(parsed["other"]["Stop"][0]["command"], "./x.sh");

    uninstall(&home, &manifest);
    assert_eq!(
        serde_json::from_str::<Value>(&home.read(MCP)).unwrap(),
        serde_json::from_str::<Value>(mcp).unwrap()
    );
    assert_eq!(
        serde_json::from_str::<Value>(&home.read(HOOKS)).unwrap(),
        serde_json::from_str::<Value>(hooks).unwrap()
    );
}

#[test]
fn antigravity_refresh_rewrites_an_older_axl_path_without_adopting_it() {
    let home = Temp::new();
    let mut manifest = Manifest::default();
    let (plan, entries, _) =
        installer::plan_install(home.path(), Path::new("/old/axl"), &manifest).unwrap();
    apply(&plan, datetime!(2026-12-06 12:00:00 UTC)).unwrap();
    for entry in entries {
        manifest.record(entry);
    }
    // A fresh manifest (as after a lost one) still treats the old hook entry as Axle's.
    let adopted = install(&home, &mut Manifest::default());
    assert!(
        adopted.iter().all(|a| !a.contains("hooks.json")),
        "{adopted:?}"
    );
    let parsed: Value = serde_json::from_str(&home.read(HOOKS)).unwrap();
    assert_eq!(parsed["axle"]["Stop"], handler("stop"));
    uninstall(&home, &manifest);
    assert!(!home.path().join(HOOKS).exists());
}

#[test]
fn antigravity_leaves_a_changed_entry_alone_at_uninstall() {
    let home = Temp::new();
    let mut manifest = Manifest::default();
    install(&home, &mut manifest);
    home.write(
        HOOKS,
        r#"{"axle":{"Stop":[{"type":"command","command":"./user-took-it-over.sh"}]}}"#,
    );
    uninstall(&home, &manifest);
    let parsed: Value = serde_json::from_str(&home.read(HOOKS)).unwrap();
    assert_eq!(
        parsed["axle"]["Stop"][0]["command"],
        "./user-took-it-over.sh"
    );
}

#[test]
fn antigravity_unreadable_files_need_a_manual_step() {
    let home = Temp::new();
    home.write(HOOKS, "[1, 2]");
    let err = installer::plan_install(home.path(), Path::new(AXL), &Manifest::default())
        .unwrap_err()
        .to_string();
    assert!(err.contains("manual step"), "{err}");
}

#[test]
fn antigravity_is_detected_and_named() {
    let home = Temp::new();
    // `~/.gemini` alone is Gemini CLI's.
    std::fs::create_dir_all(home.path().join(".gemini")).unwrap();
    assert!(!Harness::Antigravity.detect(home.path(), None));
    for dir in [
        ".gemini/antigravity",
        ".gemini/antigravity-cli",
        ".gemini/antigravity-ide",
    ] {
        let home = Temp::new();
        std::fs::create_dir_all(home.path().join(dir)).unwrap();
        assert!(Harness::Antigravity.detect(home.path(), None), "{dir}");
    }
    // `agy` on PATH.
    let bin = Temp::new();
    fake_bin::fake_bin(bin.path(), "agy", "#!/bin/sh\nexit 0\n");
    let path_env = std::ffi::OsString::from(bin.path());
    assert!(Harness::Antigravity.detect(home.path(), Some(&path_env)));

    assert_eq!(Harness::Antigravity.name(), "antigravity");
    assert!(!Harness::Antigravity.never_woken());
    assert!(!Harness::Antigravity.pull_only());
    assert_eq!(
        HookHarness::from_args(&["--harness".into(), "antigravity".into()]),
        HookHarness::Antigravity
    );
}

/// Antigravity also reads `~/.gemini/GEMINI.md`, which the Gemini CLI install writes: that
/// block must stay the shared, harness-neutral instructions, with nothing only Gemini CLI
/// should follow.
#[test]
fn gemini_md_block_is_harness_neutral() {
    let home = Temp::new();
    let (plan, _, _) =
        gemini::plan_install(home.path(), Path::new(AXL), &Manifest::default()).unwrap();
    let gemini_md = plan
        .edits
        .iter()
        .find(|e| e.path.ends_with(".gemini/GEMINI.md"))
        .and_then(|e| e.after.clone())
        .expect("GEMINI.md planned");
    let start = gemini_md.find("# >>> axle >>>").unwrap();
    let end = gemini_md.find("# <<< axle <<<").unwrap();
    let block = &gemini_md[start..end];
    assert!(block.contains(INSTRUCTIONS.trim()), "{block}");
    let lower = block.to_ascii_lowercase();
    for gemini_only in [
        "gemini",
        "modelsteering",
        "backgroundcompletion",
        "settings.json",
    ] {
        assert!(!lower.contains(gemini_only), "{gemini_only} in {block}");
    }
}
