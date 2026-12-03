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
    assert_eq!(settings["experimental"]["modelSteering"], true);
    assert_eq!(
        settings["mcpServers"]["axle"]["args"],
        serde_json::json!(["bridge", "--harness", "gemini"])
    );
    assert_eq!(
        settings["hooks"]["BeforeAgent"][0]["hooks"][0]["command"],
        "local-hook"
    );
    for event in ["SessionStart", "BeforeAgent", "AfterAgent"] {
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
fn gemini_model_steering_is_enabled_and_restored() {
    let home = Temp::new();
    let original = serde_json::json!({
        "theme": "dark",
        "experimental": {"modelSteering": false, "other": true},
        "tools": {"shell": {"backgroundCompletionBehavior": "notify"}}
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
    assert_eq!(installed["experimental"]["modelSteering"], true);
    assert_eq!(installed["experimental"]["other"], true);
    assert!(installer::model_steering_enabled(home.path()));

    let uninstall = installer::plan_uninstall(home.path(), &manifest).unwrap();
    apply(&uninstall, datetime!(2026-12-03 12:30:00 UTC)).unwrap();
    let restored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.path().join(".gemini/settings.json")).unwrap())
            .unwrap();
    assert_eq!(restored, original);
    assert!(!installer::model_steering_enabled(home.path()));
}

#[test]
fn gemini_model_steering_is_removed_when_added() {
    let home = Temp::new();
    let original = serde_json::json!({"experimental": {"other": true}});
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
    assert!(!installer::model_steering_enabled(home.path()));
}

#[test]
fn gemini_before_agent_registers_once_and_uninstalls() {
    let home = Temp::new();
    let original = serde_json::json!({
        "hooks": {
            "BeforeAgent": [{
                "matcher": "*",
                "hooks": [{"name": "local", "type": "command", "command": "local-hook"}]
            }],
            "AfterAgent": [{
                "matcher": "other",
                "hooks": [{"name": "other", "type": "command", "command": "other-hook"}]
            }]
        },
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

    let before_rerun = std::fs::read(home.path().join(".gemini/settings.json")).unwrap();
    let (rerun, entries, _) =
        installer::plan_install(home.path(), Path::new(AXL), &manifest).unwrap();
    assert!(rerun.edits.iter().all(|edit| edit.before == edit.after));
    apply(&rerun, datetime!(2026-12-03 12:15:00 UTC)).unwrap();
    for entry in entries {
        manifest.record(entry);
    }
    assert_eq!(
        std::fs::read(home.path().join(".gemini/settings.json")).unwrap(),
        before_rerun
    );

    let installed: serde_json::Value = serde_json::from_slice(&before_rerun).unwrap();
    let before_agent = installed["hooks"]["BeforeAgent"].as_array().unwrap();
    let axle_hooks: Vec<_> = before_agent
        .iter()
        .flat_map(|group| group["hooks"].as_array().unwrap())
        .filter(|hook| hook["name"] == "axle-user-prompt-submit")
        .collect();
    assert_eq!(axle_hooks.len(), 1);
    assert_eq!(
        axle_hooks[0]["command"],
        format!("{AXL} hook user-prompt-submit --harness gemini")
    );
    assert!(before_agent.iter().any(|group| {
        group["hooks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hook| hook["command"] == "local-hook")
    }));

    let uninstall = installer::plan_uninstall(home.path(), &manifest).unwrap();
    apply(&uninstall, datetime!(2026-12-03 12:30:00 UTC)).unwrap();
    let restored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.path().join(".gemini/settings.json")).unwrap())
            .unwrap();
    assert_eq!(
        restored["hooks"]["BeforeAgent"],
        original["hooks"]["BeforeAgent"]
    );
    assert_eq!(
        restored["hooks"]["AfterAgent"],
        original["hooks"]["AfterAgent"]
    );
    assert_eq!(restored["theme"], "dark");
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
fn gemini_hook_paths_with_spaces_are_quoted_and_rewritten_once() {
    let home = Temp::new();
    home.write(
        ".gemini/settings.json",
        r#"{"hooks":{"BeforeAgent":[{"matcher":"*","hooks":[{"name":"local","type":"command","command":"local-hook"}]}],"AfterAgent":[{"matcher":"other","hooks":[{"name":"other","type":"command","command":"other-hook"}]}]}}"#,
    );
    let old_axl = Path::new("/Users/a b/bin/axl");
    let new_axl = Path::new("/Users/c d/bin/axl");
    let mut manifest = Manifest::default();

    let (plan, entries, _) = installer::plan_install(home.path(), old_axl, &manifest).unwrap();
    apply(&plan, datetime!(2026-12-03 12:00:00 UTC)).unwrap();
    for entry in entries {
        manifest.record(entry);
    }
    let installed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.path().join(".gemini/settings.json")).unwrap())
            .unwrap();
    assert_eq!(
        installed["hooks"]["SessionStart"][0]["hooks"][0]["command"],
        "'/Users/a b/bin/axl' hook session-start --harness gemini"
    );

    let (plan, entries, _) = installer::plan_install(home.path(), new_axl, &manifest).unwrap();
    apply(&plan, datetime!(2026-12-03 12:30:00 UTC)).unwrap();
    for entry in entries {
        manifest.record(entry);
    }
    let rewritten: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.path().join(".gemini/settings.json")).unwrap())
            .unwrap();
    for (event, matcher, hook_name) in [
        ("SessionStart", "startup", "axle-session-start"),
        ("SessionStart", "resume", "axle-session-start"),
        ("SessionStart", "clear", "axle-session-start"),
        ("AfterAgent", "*", "axle-stop"),
    ] {
        let groups = rewritten["hooks"][event].as_array().unwrap();
        let group = groups
            .iter()
            .find(|group| group["matcher"] == matcher)
            .unwrap();
        let axle_hooks: Vec<_> = group["hooks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|hook| hook["name"] == hook_name)
            .collect();
        let hook_event = if event == "AfterAgent" {
            "stop"
        } else {
            "session-start"
        };
        assert_eq!(axle_hooks.len(), 1, "{event} matcher {matcher}");
        assert_eq!(
            axle_hooks[0]["command"],
            format!("'/Users/c d/bin/axl' hook {hook_event} --harness gemini")
        );
    }
    assert_eq!(
        rewritten["hooks"]["BeforeAgent"][0]["hooks"][0]["command"],
        "local-hook"
    );
    assert_eq!(rewritten["hooks"]["AfterAgent"][0]["matcher"], "other");
    assert_eq!(
        rewritten["hooks"]["AfterAgent"][0]["hooks"][0]["command"],
        "other-hook"
    );
}

#[test]
fn gemini_uninstall_removes_quoted_hooks_and_restores_other_settings() {
    let home = Temp::new();
    let original = serde_json::json!({
        "theme": "dark",
        "tools": {
            "allowed": ["git"],
            "shell": {
                "pager": "less",
                "backgroundCompletionBehavior": "notify"
            }
        },
        "hooks": {
            "BeforeAgent": [{
                "matcher": "*",
                "hooks": [{"name": "local", "type": "command", "command": "local-hook"}]
            }],
            "AfterAgent": [{
                "matcher": "other",
                "hooks": [{"name": "other", "type": "command", "command": "other-hook"}]
            }]
        }
    });
    home.write(
        ".gemini/settings.json",
        &serde_json::to_string_pretty(&original).unwrap(),
    );
    let axl = Path::new("/Users/a b/bin/axl");
    let mut manifest = Manifest::default();
    let (plan, entries, _) = installer::plan_install(home.path(), axl, &manifest).unwrap();
    apply(&plan, datetime!(2026-12-03 12:00:00 UTC)).unwrap();
    for entry in entries {
        manifest.record(entry);
    }

    let uninstall = installer::plan_uninstall(home.path(), &manifest).unwrap();
    apply(&uninstall, datetime!(2026-12-03 12:30:00 UTC)).unwrap();

    let restored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.path().join(".gemini/settings.json")).unwrap())
            .unwrap();
    assert_eq!(restored["theme"], original["theme"]);
    assert_eq!(restored["tools"], original["tools"]);
    assert_eq!(
        restored["hooks"]["BeforeAgent"],
        original["hooks"]["BeforeAgent"]
    );
    assert_eq!(
        restored["hooks"]["AfterAgent"],
        original["hooks"]["AfterAgent"]
    );
    assert!(restored.get("mcpServers").is_none());
    assert!(restored["hooks"].get("SessionStart").is_none());
}

#[test]
fn gemini_does_not_adopt_a_custom_hook_with_an_axle_name() {
    let home = Temp::new();
    let custom_hook = serde_json::json!({
        "matcher": "*",
        "hooks": [{
            "name": "axle-stop",
            "type": "command",
            "command": "custom-wrapper hook stop --harness gemini"
        }]
    });
    let original = serde_json::json!({
        "theme": "dark",
        "tools": {
            "shell": {"backgroundCompletionBehavior": "notify"}
        },
        "hooks": {
            "AfterAgent": [custom_hook.clone()],
            "BeforeAgent": [{
                "matcher": "*",
                "hooks": [{"name": "local", "type": "command", "command": "local-hook"}]
            }]
        }
    });
    home.write(
        ".gemini/settings.json",
        &serde_json::to_string_pretty(&original).unwrap(),
    );
    let axl = Path::new("/Users/a b/O'Neil/bin/axl");
    let mut manifest = Manifest::default();
    let (plan, entries, _) = installer::plan_install(home.path(), axl, &manifest).unwrap();
    apply(&plan, datetime!(2026-12-03 12:00:00 UTC)).unwrap();
    for entry in entries {
        manifest.record(entry);
    }

    let installed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.path().join(".gemini/settings.json")).unwrap())
            .unwrap();
    assert_eq!(installed["hooks"]["AfterAgent"][0], custom_hook);
    let managed: Vec<_> = installed["hooks"]["AfterAgent"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|group| group["hooks"].as_array().unwrap())
        .filter(|hook| hook["name"] == "axle-stop")
        .collect();
    assert_eq!(managed.len(), 2);
    assert_eq!(
        managed[1]["command"],
        "'/Users/a b/O'\\''Neil/bin/axl' hook stop --harness gemini"
    );

    let uninstall = installer::plan_uninstall(home.path(), &manifest).unwrap();
    apply(&uninstall, datetime!(2026-12-03 12:30:00 UTC)).unwrap();
    let restored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.path().join(".gemini/settings.json")).unwrap())
            .unwrap();
    assert_eq!(
        restored["hooks"]["AfterAgent"],
        original["hooks"]["AfterAgent"]
    );
    assert_eq!(
        restored["hooks"]["BeforeAgent"],
        original["hooks"]["BeforeAgent"]
    );
    assert_eq!(restored["tools"], original["tools"]);
    assert_eq!(restored["theme"], original["theme"]);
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
