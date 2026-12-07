use std::path::{Path, PathBuf};

use axle::hook::Harness as HookHarness;
use axle::install::{Harness, Manifest, apply, devin as installer};
use serde_json::{Value, json};
use time::macros::datetime;

const AXL: &str = "/opt/axl/bin/axl";

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("axl-devin-{}", uuid::Uuid::now_v7()));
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

fn handler(config: &Value, event: &str) -> Value {
    config["hooks"][event]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|g| g["hooks"].as_array().unwrap().iter())
        .find(|h| {
            h["command"]
                .as_str()
                .is_some_and(|c| c.ends_with("--harness devin"))
        })
        .cloned()
        .unwrap_or(Value::Null)
}

const CONFIG: &str = ".config/devin/config.json";
const MCP: &str = ".config/devin/mcp_config.json";
const RULES: &str = ".config/devin/AGENTS.md";

#[test]
fn install_devin_round_trip() {
    let home = Temp::new();
    let mcp = r#"{
  // mine
  "mcpServers": {"docs": {"command": "docs-mcp"}}
}
"#;
    let config = r#"{
  "permissions": {"allow": ["Read(**)"]},
  "read_config_from": {"cursor": false},
  "hooks": {
    "PreToolUse": [{"matcher": "exec", "hooks": [{"type": "command", "command": "check.sh"}]}],
    "Stop": [{"hooks": [{"type": "command", "command": "notify.sh"}]}]
  }
}
"#;
    let rules = "# My rules\n\nBe brief.\n";
    home.write(MCP, mcp);
    home.write(CONFIG, config);
    home.write(RULES, rules);

    let mut manifest = Manifest::default();
    let adopted = install(&home, &mut manifest);
    assert!(adopted.is_empty(), "{adopted:?}");

    let text = home.read(MCP);
    assert!(text.contains("// mine"), "{text}");
    let parsed = jsonc(&text);
    assert_eq!(parsed["mcpServers"]["docs"]["command"], "docs-mcp");
    assert_eq!(
        parsed["mcpServers"]["axle"],
        json!({"command": AXL, "args": ["bridge", "--harness", "devin"]})
    );

    let parsed: Value = serde_json::from_str(&home.read(CONFIG)).unwrap();
    assert_eq!(parsed["permissions"]["allow"][0], "Read(**)");
    assert_eq!(parsed["read_config_from"]["cursor"], false);
    assert_eq!(
        parsed["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
        "check.sh"
    );
    assert_eq!(
        parsed["hooks"]["Stop"][0]["hooks"][0]["command"],
        "notify.sh"
    );
    for (event, arg) in [
        ("SessionStart", "session-start"),
        ("UserPromptSubmit", "user-prompt-submit"),
        ("PostToolUse", "post-tool-use"),
        ("Stop", "stop"),
    ] {
        assert_eq!(
            handler(&parsed, event),
            json!({"type": "command", "command": format!("{AXL} hook {arg} --harness devin"),
                "timeout": 10}),
            "{event}"
        );
    }

    let rules_after = home.read(RULES);
    assert!(rules_after.starts_with(rules));
    assert!(rules_after.contains("# >>> axle >>>"));
    assert!(rules_after.contains(installer::DELIVERY_NOTE));

    // A re-run changes nothing.
    let (again, _, _) = installer::plan_install(home.path(), Path::new(AXL), &manifest).unwrap();
    assert!(again.edits.iter().all(|e| e.before == e.after));

    uninstall(&home, &manifest);
    assert_eq!(jsonc(&home.read(MCP)), jsonc(mcp));
    assert!(home.read(MCP).contains("// mine"));
    assert_eq!(
        serde_json::from_str::<Value>(&home.read(CONFIG)).unwrap(),
        serde_json::from_str::<Value>(config).unwrap()
    );
    assert_eq!(home.read(RULES), rules);
}

#[test]
fn devin_uninstall_removes_the_files_it_created() {
    let home = Temp::new();
    let mut manifest = Manifest::default();
    install(&home, &mut manifest);
    uninstall(&home, &manifest);
    for rel in [MCP, CONFIG, RULES] {
        assert!(!home.path().join(rel).exists(), "{rel} left behind");
    }
}

#[test]
fn devin_keeps_a_config_it_did_not_create() {
    let home = Temp::new();
    let config = "{\n  \"permissions\": {}\n}\n";
    home.write(CONFIG, config);
    let mut manifest = Manifest::default();
    install(&home, &mut manifest);
    uninstall(&home, &manifest);
    assert_eq!(
        serde_json::from_str::<Value>(&home.read(CONFIG)).unwrap(),
        serde_json::from_str::<Value>(config).unwrap()
    );
}

#[test]
fn devin_adopts_hand_made_entries_and_restores_them() {
    let home = Temp::new();
    let mcp = r#"{"mcpServers":{"axle":{"command":"axl","args":["bridge"]}}}"#;
    let config = r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"axl hook stop --harness devin"}]}]}}"#;
    home.write(MCP, mcp);
    home.write(CONFIG, config);

    let mut manifest = Manifest::default();
    let adopted = install(&home, &mut manifest);
    assert_eq!(adopted.len(), 2, "{adopted:?}");
    let parsed: Value = serde_json::from_str(&home.read(CONFIG)).unwrap();
    assert_eq!(parsed["hooks"]["Stop"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["hooks"]["Stop"][0]["hooks"][0]["timeout"], 10);

    uninstall(&home, &manifest);
    assert_eq!(
        serde_json::from_str::<Value>(&home.read(MCP)).unwrap(),
        serde_json::from_str::<Value>(mcp).unwrap()
    );
    assert_eq!(
        serde_json::from_str::<Value>(&home.read(CONFIG)).unwrap(),
        serde_json::from_str::<Value>(config).unwrap()
    );
}

#[test]
fn devin_leaves_other_harnesses_hooks_alone() {
    let home = Temp::new();
    // Claude Code's Axle commands (Devin also loads Claude Code's hook files) are not Devin's.
    let config = r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"axl hook stop --harness kiro"},{"type":"command","command":"axl hook stop"}]}]}}"#;
    home.write(CONFIG, config);
    let mut manifest = Manifest::default();
    install(&home, &mut manifest);
    let parsed: Value = serde_json::from_str(&home.read(CONFIG)).unwrap();
    assert_eq!(parsed["hooks"]["Stop"].as_array().unwrap().len(), 2);
    uninstall(&home, &manifest);
    assert_eq!(
        serde_json::from_str::<Value>(&home.read(CONFIG)).unwrap(),
        serde_json::from_str::<Value>(config).unwrap()
    );
}

#[test]
fn devin_unreadable_config_needs_a_manual_step() {
    let home = Temp::new();
    home.write(CONFIG, r#"{"hooks": []}"#);
    let err = installer::plan_install(home.path(), Path::new(AXL), &Manifest::default())
        .unwrap_err()
        .to_string();
    assert!(err.contains("hooks"), "{err}");
}

#[test]
fn devin_is_detected_and_named() {
    let home = Temp::new();
    assert!(!Harness::Devin.detect(home.path(), None));
    std::fs::create_dir_all(home.path().join(".config/devin")).unwrap();
    assert!(Harness::Devin.detect(home.path(), None));
    assert_eq!(Harness::Devin.name(), "devin");
    assert!(!Harness::Devin.pull_only());
    assert!(Harness::Devin.never_woken());
    assert_eq!(
        HookHarness::from_args(&["--harness".into(), "devin".into()]),
        HookHarness::Devin
    );
}
