use std::path::{Path, PathBuf};

use axle::hook::{Event, Harness as HookHarness, format::gemini};
use axle::install::{Manifest, apply, gemini as installer};
use time::macros::datetime;

const AXL: &str = "/opt/axl/bin/axl";

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("axl-gemini-{}", uuid::Uuid::now_v7()));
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
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn install_gemini_round_trip() {
    let home = Temp::new();
    let original = "// keep Gemini settings\n{\n  \"theme\": \"dark\",\n  \"mcpServers\": {\n    \"docs\": {\"command\": \"docs-mcp\"}\n  }\n}\n";
    home.write(".gemini/settings.json", original);
    home.write(
        ".gemini/GEMINI.md",
        "# Local instructions\nKeep this text.\n",
    );
    let starting = [".gemini/settings.json", ".gemini/GEMINI.md"]
        .map(|p| (p, std::fs::read(home.path().join(p)).unwrap()));

    let mut manifest = Manifest::default();
    let (plan, entries, _) =
        installer::plan_install(home.path(), Path::new(AXL), &manifest).unwrap();
    apply(&plan, datetime!(2026-12-03 12:00:00 UTC)).unwrap();
    for entry in entries {
        manifest.record(entry);
    }

    let installed = std::fs::read_to_string(home.path().join(".gemini/settings.json")).unwrap();
    assert!(installed.starts_with("// keep Gemini settings"));
    let settings = jsonc_parser::cst::CstRootNode::parse(&installed, &Default::default())
        .unwrap()
        .to_serde_value()
        .unwrap();
    assert_eq!(settings["theme"], "dark");
    assert_eq!(settings["mcpServers"]["docs"]["command"], "docs-mcp");
    assert_eq!(
        settings["mcpServers"]["axle"]["args"],
        serde_json::json!(["bridge", "--harness", "gemini"])
    );
    let instructions = std::fs::read_to_string(home.path().join(".gemini/GEMINI.md")).unwrap();
    assert!(instructions.starts_with("# Local instructions"));
    assert!(instructions.contains("# >>> axle >>>"));

    let (again, _, _) = installer::plan_install(home.path(), Path::new(AXL), &manifest).unwrap();
    assert!(again.edits.iter().all(|edit| edit.before == edit.after));
    let uninstall = installer::plan_uninstall(home.path(), &manifest).unwrap();
    apply(&uninstall, datetime!(2026-12-03 12:30:00 UTC)).unwrap();
    for (rel, bytes) in starting {
        assert_eq!(std::fs::read(home.path().join(rel)).unwrap(), bytes);
    }
}

#[test]
fn gemini_settings_inject_set() {
    let home = Temp::new();
    home.write(
        ".gemini/settings.json",
        r#"{"hooks":{"BeforeAgent":[{"matcher":"*","hooks":[{"name":"local","type":"command","command":"local-hook"}]}]}}"#,
    );
    let (plan, _, _) =
        installer::plan_install(home.path(), Path::new(AXL), &Manifest::default()).unwrap();
    apply(&plan, datetime!(2026-12-03 12:00:00 UTC)).unwrap();
    let settings: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.path().join(".gemini/settings.json")).unwrap())
            .unwrap();
    assert_eq!(settings["mcpServers"]["axle"]["command"], AXL);
    assert_eq!(
        settings["tools"]["shell"]["backgroundCompletionBehavior"],
        "inject"
    );
    assert_eq!(
        settings["mcpServers"]["axle"]["args"],
        serde_json::json!(["bridge", "--harness", "gemini"])
    );
    assert_eq!(
        settings["hooks"]["BeforeAgent"][0]["hooks"][0]["command"],
        "local-hook"
    );
    for event in ["SessionStart", "AfterAgent"] {
        assert!(
            settings["hooks"][event].as_array().is_some(),
            "missing {event}: {settings}"
        );
    }
    let matchers: Vec<_> = settings["hooks"]["SessionStart"]
        .as_array()
        .unwrap()
        .iter()
        .map(|group| group["matcher"].as_str().unwrap())
        .collect();
    assert_eq!(matchers, ["startup", "resume", "clear"]);
}

#[test]
fn gemini_background_completion_behavior_is_restored() {
    let home = Temp::new();
    let original = serde_json::json!({
        "theme": "dark",
        "tools": {
            "allowed": ["git"],
            "shell": {
                "pager": "less",
                "backgroundCompletionBehavior": "notify"
            }
        }
    });
    home.write(
        ".gemini/settings.json",
        &serde_json::to_string_pretty(&original).unwrap(),
    );

    let mut manifest = Manifest::default();
    let (plan, entries, _) =
        installer::plan_install(home.path(), Path::new(AXL), &manifest).unwrap();
    apply(&plan, datetime!(2026-12-03 12:00:00 UTC)).unwrap();
    for entry in entries {
        manifest.record(entry);
    }
    let installed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.path().join(".gemini/settings.json")).unwrap())
            .unwrap();
    assert_eq!(
        installed["tools"]["shell"]["backgroundCompletionBehavior"],
        "inject"
    );
    assert_eq!(installed["tools"]["allowed"], serde_json::json!(["git"]));
    assert_eq!(installed["tools"]["shell"]["pager"], "less");
    assert_eq!(installed["theme"], "dark");

    let uninstall = installer::plan_uninstall(home.path(), &manifest).unwrap();
    apply(&uninstall, datetime!(2026-12-03 12:30:00 UTC)).unwrap();
    let restored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.path().join(".gemini/settings.json")).unwrap())
            .unwrap();
    assert_eq!(restored, original);
}

#[test]
fn gemini_background_completion_behavior_is_removed_when_added() {
    let home = Temp::new();
    let original = serde_json::json!({
        "tools": {"allowed": ["git"], "shell": {"pager": "less"}},
        "theme": "dark"
    });
    home.write(
        ".gemini/settings.json",
        &serde_json::to_string_pretty(&original).unwrap(),
    );

    let mut manifest = Manifest::default();
    let (plan, entries, _) =
        installer::plan_install(home.path(), Path::new(AXL), &manifest).unwrap();
    apply(&plan, datetime!(2026-12-03 12:00:00 UTC)).unwrap();
    for entry in entries {
        manifest.record(entry);
    }
    let uninstall = installer::plan_uninstall(home.path(), &manifest).unwrap();
    apply(&uninstall, datetime!(2026-12-03 12:30:00 UTC)).unwrap();

    let restored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.path().join(".gemini/settings.json")).unwrap())
            .unwrap();
    assert_eq!(restored, original);
}

#[test]
fn gemini_after_agent_denies_with_wake() {
    let output = gemini::format(
        Event::Stop,
        Some(r#"{"decision":"block","reason":"[axl wake] read your inbox"}"#),
    );
    let json: serde_json::Value = serde_json::from_str(output.as_deref().unwrap()).unwrap();
    assert_eq!(json["decision"], "deny");
    assert_eq!(json["reason"], "[axl wake] read your inbox");
}

#[test]
fn gemini_launcher_gives_first_turn() {
    let args = axle::cli::gemini::launch_args(&["--model".into(), "gemini-2.5-pro".into()]);
    assert_eq!(args[0], "--prompt-interactive");
    assert!(args[1].contains("whoami"));
    assert!(args[1].contains("axl watch --session-from-hook --once"));
    assert!(args[1].contains("re-arm"));
    assert_eq!(&args[2..], ["--model", "gemini-2.5-pro"]);
    assert_eq!(
        HookHarness::from_args(&["--harness=gemini".into()]),
        HookHarness::Gemini
    );
}
