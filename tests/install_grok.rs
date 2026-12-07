use std::path::{Path, PathBuf};

use axle::hook::Harness as HookHarness;
use axle::install::{Harness, Manifest, apply, grok as installer};
use serde_json::{Value, json};
use time::macros::datetime;

const AXL: &str = "/opt/axl/bin/axl";

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("axl-grok-{}", uuid::Uuid::now_v7()));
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

fn handler(hooks: &Value, event: &str) -> Value {
    hooks["hooks"][event]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|g| g["hooks"].as_array().unwrap().iter())
        .find(|h| {
            h["command"]
                .as_str()
                .is_some_and(|c| c.ends_with("--harness grok"))
        })
        .cloned()
        .unwrap_or(Value::Null)
}

#[test]
fn install_grok_round_trip() {
    let home = Temp::new();
    let config =
        "# my grok config\nmodel = \"grok-4\"\n\n[mcp_servers.docs]\ncommand = \"docs-mcp\"\n";
    let hooks = r#"{
  // mine
  "hooks": {
    "PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "check.sh"}]}],
    "Stop": [{"hooks": [{"type": "command", "command": "notify.sh"}]}]
  }
}
"#;
    let rules = "Keep this rule.\n";
    home.write(".grok/config.toml", config);
    home.write(".grok/hooks/axle.json", hooks);
    home.write(".grok/rules/axle.md", rules);

    let mut manifest = Manifest::default();
    let adopted = install(&home, &mut manifest);
    assert!(adopted.is_empty(), "{adopted:?}");

    let doc: toml::Table = toml::from_str(&home.read(".grok/config.toml")).unwrap();
    assert_eq!(doc["model"].as_str(), Some("grok-4"));
    assert_eq!(
        doc["mcp_servers"]["docs"]["command"].as_str(),
        Some("docs-mcp")
    );
    assert_eq!(doc["mcp_servers"]["axle"]["command"].as_str(), Some(AXL));
    assert_eq!(
        serde_json::to_value(&doc["mcp_servers"]["axle"]["args"]).unwrap(),
        json!(["bridge", "--harness", "grok"])
    );
    assert!(
        home.read(".grok/config.toml")
            .starts_with("# my grok config\n")
    );

    let text = home.read(".grok/hooks/axle.json");
    assert!(text.contains("// mine"), "{text}");
    let parsed: Value = jsonc(&text);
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
        ("PostToolUse", "post-tool-use"),
        ("Stop", "stop"),
    ] {
        assert_eq!(
            handler(&parsed, event),
            json!({"type": "command", "command": format!("{AXL} hook {arg} --harness grok"),
                "timeout": 10}),
            "{event}"
        );
    }

    let rules_after = home.read(".grok/rules/axle.md");
    assert!(rules_after.starts_with(rules));
    assert!(rules_after.contains("# >>> axle >>>"));
    assert!(rules_after.contains(installer::MONITOR_NOTE));

    // A re-run changes nothing, and refresh sees it as configured.
    let (again, _, _) = installer::plan_install(home.path(), Path::new(AXL), &manifest).unwrap();
    assert!(again.edits.iter().all(|e| e.before == e.after));

    uninstall(&home, &manifest);
    assert_eq!(home.read(".grok/config.toml"), config);
    let restored: Value = jsonc(&home.read(".grok/hooks/axle.json"));
    let original: Value = jsonc(hooks);
    assert_eq!(restored, original);
    assert_eq!(home.read(".grok/rules/axle.md"), rules);
}

#[test]
fn grok_uninstall_removes_the_files_it_created() {
    let home = Temp::new();
    let mut manifest = Manifest::default();
    install(&home, &mut manifest);
    assert!(home.path().join(".grok/hooks/axle.json").exists());
    uninstall(&home, &manifest);
    for rel in [
        ".grok/config.toml",
        ".grok/hooks/axle.json",
        ".grok/rules/axle.md",
    ] {
        assert!(!home.path().join(rel).exists(), "{rel} left behind");
    }
}

#[test]
fn grok_adopts_hand_made_entries_and_restores_them() {
    let home = Temp::new();
    let config = "[mcp_servers.axle]\ncommand = \"axl\"\nargs = [\"bridge\"]\n";
    let hooks = r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"axl hook stop --harness grok"}]}]}}"#;
    home.write(".grok/config.toml", config);
    home.write(".grok/hooks/axle.json", hooks);

    let mut manifest = Manifest::default();
    let adopted = install(&home, &mut manifest);
    assert_eq!(adopted.len(), 2, "{adopted:?}");
    let parsed: Value = serde_json::from_str(&home.read(".grok/hooks/axle.json")).unwrap();
    // The hand-made Stop handler is replaced in place, not duplicated.
    assert_eq!(parsed["hooks"]["Stop"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["hooks"]["Stop"][0]["hooks"][0]["timeout"], 10);

    uninstall(&home, &manifest);
    let doc: toml::Table = toml::from_str(&home.read(".grok/config.toml")).unwrap();
    assert_eq!(doc["mcp_servers"]["axle"]["command"].as_str(), Some("axl"));
    assert_eq!(
        serde_json::to_value(&doc["mcp_servers"]["axle"]["args"]).unwrap(),
        json!(["bridge"])
    );
    let parsed: Value = serde_json::from_str(&home.read(".grok/hooks/axle.json")).unwrap();
    assert_eq!(parsed, serde_json::from_str::<Value>(hooks).unwrap());
}

#[test]
fn grok_leaves_other_harnesses_hooks_alone() {
    let home = Temp::new();
    // Cursor's and Claude Code's Axle commands are not Grok's, even in Grok's own file.
    let hooks = r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"axl hook stop --harness cursor"},{"type":"command","command":"axl hook stop"}]}]}}"#;
    home.write(".grok/hooks/axle.json", hooks);
    let mut manifest = Manifest::default();
    install(&home, &mut manifest);
    let parsed: Value = serde_json::from_str(&home.read(".grok/hooks/axle.json")).unwrap();
    assert_eq!(parsed["hooks"]["Stop"].as_array().unwrap().len(), 2);
    uninstall(&home, &manifest);
    let parsed: Value = serde_json::from_str(&home.read(".grok/hooks/axle.json")).unwrap();
    assert_eq!(parsed, serde_json::from_str::<Value>(hooks).unwrap());
}

#[test]
fn grok_invalid_config_needs_a_manual_step() {
    let home = Temp::new();
    home.write(".grok/config.toml", "this is = = not toml");
    let err = installer::plan_install(home.path(), Path::new(AXL), &Manifest::default())
        .unwrap_err()
        .to_string();
    assert!(err.contains("[mcp_servers.axle]"), "{err}");
}

#[test]
fn grok_is_detected_and_named() {
    let home = Temp::new();
    assert!(!Harness::Grok.detect(home.path(), None));
    std::fs::create_dir_all(home.path().join(".grok")).unwrap();
    assert!(Harness::Grok.detect(home.path(), None));
    assert_eq!(Harness::Grok.name(), "grok");
    assert_eq!(
        HookHarness::from_args(&["--harness".into(), "grok".into()]),
        HookHarness::Grok
    );
}
