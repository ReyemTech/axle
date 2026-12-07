use std::path::{Path, PathBuf};

use axle::hook::Harness as HookHarness;
use axle::install::{Harness, Manifest, apply, kiro as installer};
use serde_json::{Value, json};
use time::macros::datetime;

const AXL: &str = "/opt/axl/bin/axl";

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("axl-kiro-{}", uuid::Uuid::now_v7()));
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

fn axle_hook(hooks: &Value, trigger: &str) -> Value {
    hooks["hooks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| {
            h["trigger"] == trigger
                && h["action"]["command"]
                    .as_str()
                    .is_some_and(|c| c.ends_with("--harness kiro"))
        })
        .cloned()
        .unwrap_or(Value::Null)
}

#[test]
fn install_kiro_round_trip() {
    let home = Temp::new();
    let mcp = r#"{
  // mine
  "mcpServers": {
    "docs": {"command": "docs-mcp", "autoApprove": ["*"]}
  }
}
"#;
    let hooks = r#"{
  "version": "v1",
  "hooks": [
    {"name": "lint", "trigger": "PostFileSave", "action": {"type": "command", "command": "npm run lint"}}
  ]
}
"#;
    let steering = "---\ninclusion: always\n---\nKeep this rule.\n";
    home.write(".kiro/settings/mcp.json", mcp);
    home.write(".kiro/hooks/axle.json", hooks);
    home.write(".kiro/steering/axle.md", steering);

    let mut manifest = Manifest::default();
    let adopted = install(&home, &mut manifest);
    assert!(adopted.is_empty(), "{adopted:?}");

    let text = home.read(".kiro/settings/mcp.json");
    assert!(text.contains("// mine"), "{text}");
    let parsed = jsonc(&text);
    assert_eq!(parsed["mcpServers"]["docs"]["command"], "docs-mcp");
    assert_eq!(
        parsed["mcpServers"]["axle"],
        json!({"command": AXL, "args": ["bridge", "--harness", "kiro"]})
    );

    let parsed: Value = serde_json::from_str(&home.read(".kiro/hooks/axle.json")).unwrap();
    assert_eq!(parsed["version"], "v1");
    assert_eq!(parsed["hooks"][0]["name"], "lint");
    for (trigger, arg) in [
        ("SessionStart", "session-start"),
        ("UserPromptSubmit", "user-prompt-submit"),
        ("Stop", "stop"),
    ] {
        assert_eq!(
            axle_hook(&parsed, trigger),
            json!({"name": format!("axle-{arg}"), "trigger": trigger,
                "action": {"type": "command", "command": format!("{AXL} hook {arg} --harness kiro")},
                "timeout": 10}),
            "{trigger}"
        );
    }

    let steering_after = home.read(".kiro/steering/axle.md");
    assert!(steering_after.starts_with(steering));
    assert!(steering_after.contains("# >>> axle >>>"));
    assert!(steering_after.contains(installer::DELIVERY_NOTE));

    // A re-run changes nothing.
    let (again, _, _) = installer::plan_install(home.path(), Path::new(AXL), &manifest).unwrap();
    assert!(again.edits.iter().all(|e| e.before == e.after));

    uninstall(&home, &manifest);
    assert_eq!(jsonc(&home.read(".kiro/settings/mcp.json")), jsonc(mcp));
    assert!(home.read(".kiro/settings/mcp.json").contains("// mine"));
    assert_eq!(
        serde_json::from_str::<Value>(&home.read(".kiro/hooks/axle.json")).unwrap(),
        serde_json::from_str::<Value>(hooks).unwrap()
    );
    assert_eq!(home.read(".kiro/steering/axle.md"), steering);
}

#[test]
fn kiro_uninstall_removes_the_files_it_created() {
    let home = Temp::new();
    let mut manifest = Manifest::default();
    install(&home, &mut manifest);
    let steering = home.read(".kiro/steering/axle.md");
    assert!(
        steering.starts_with("---\ninclusion: always\n---\n"),
        "{steering}"
    );
    uninstall(&home, &manifest);
    for rel in [
        ".kiro/settings/mcp.json",
        ".kiro/hooks/axle.json",
        ".kiro/steering/axle.md",
    ] {
        assert!(!home.path().join(rel).exists(), "{rel} left behind");
    }
}

#[test]
fn kiro_adopts_hand_made_entries_and_restores_them() {
    let home = Temp::new();
    let mcp = r#"{"mcpServers":{"axle":{"command":"axl","args":["bridge"]}}}"#;
    let hooks = r#"{"version":"v1","hooks":[{"name":"mine","trigger":"UserPromptSubmit","action":{"type":"command","command":"axl hook user-prompt-submit --harness kiro"}}]}"#;
    home.write(".kiro/settings/mcp.json", mcp);
    home.write(".kiro/hooks/axle.json", hooks);

    let mut manifest = Manifest::default();
    let adopted = install(&home, &mut manifest);
    assert_eq!(adopted.len(), 2, "{adopted:?}");
    let parsed: Value = serde_json::from_str(&home.read(".kiro/hooks/axle.json")).unwrap();
    // The hand-made hook is replaced in place, not duplicated.
    assert_eq!(parsed["hooks"].as_array().unwrap().len(), 3);
    assert_eq!(parsed["hooks"][0]["timeout"], 10);

    uninstall(&home, &manifest);
    assert_eq!(
        serde_json::from_str::<Value>(&home.read(".kiro/settings/mcp.json")).unwrap(),
        serde_json::from_str::<Value>(mcp).unwrap()
    );
    assert_eq!(
        serde_json::from_str::<Value>(&home.read(".kiro/hooks/axle.json")).unwrap(),
        serde_json::from_str::<Value>(hooks).unwrap()
    );
}

#[test]
fn kiro_leaves_other_harnesses_hooks_alone() {
    let home = Temp::new();
    let hooks = r#"{"version":"v1","hooks":[{"name":"x","trigger":"Stop","action":{"type":"command","command":"axl hook stop --harness grok"}},{"name":"y","trigger":"Stop","action":{"type":"command","command":"axl hook stop"}}]}"#;
    home.write(".kiro/hooks/axle.json", hooks);
    let mut manifest = Manifest::default();
    install(&home, &mut manifest);
    let parsed: Value = serde_json::from_str(&home.read(".kiro/hooks/axle.json")).unwrap();
    assert_eq!(parsed["hooks"].as_array().unwrap().len(), 5);
    uninstall(&home, &manifest);
    assert_eq!(
        serde_json::from_str::<Value>(&home.read(".kiro/hooks/axle.json")).unwrap(),
        serde_json::from_str::<Value>(hooks).unwrap()
    );
}

#[test]
fn kiro_unreadable_files_need_a_manual_step() {
    let home = Temp::new();
    home.write(".kiro/settings/mcp.json", "{ not json");
    let err = installer::plan_install(home.path(), Path::new(AXL), &Manifest::default())
        .unwrap_err()
        .to_string();
    assert!(err.contains("mcpServers"), "{err}");

    let home = Temp::new();
    home.write(".kiro/hooks/axle.json", r#"{"version":"v2","hooks":[]}"#);
    let err = installer::plan_install(home.path(), Path::new(AXL), &Manifest::default())
        .unwrap_err()
        .to_string();
    assert!(err.contains("version"), "{err}");
}

#[test]
fn kiro_is_detected_and_named() {
    let home = Temp::new();
    assert!(!Harness::Kiro.detect(home.path(), None));
    std::fs::create_dir_all(home.path().join(".kiro")).unwrap();
    assert!(Harness::Kiro.detect(home.path(), None));
    assert_eq!(Harness::Kiro.name(), "kiro");
    assert!(Harness::Kiro.next_prompt_only());
    assert!(!Harness::Kiro.pull_only());
    assert_eq!(
        HookHarness::from_args(&["--harness".into(), "kiro".into()]),
        HookHarness::Kiro
    );
}
