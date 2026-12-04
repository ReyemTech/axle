use std::path::{Path, PathBuf};

use axle::hook::{Event, Harness as HookHarness, format::cursor};
use axle::install::{Manifest, apply, cursor as installer};
use time::macros::datetime;

const AXL: &str = "/opt/axl/bin/axl";

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("axl-cursor-{}", uuid::Uuid::now_v7()));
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
fn install_cursor_round_trip() {
    let home = Temp::new();
    let original_mcp = r#"{"mcpServers":{"docs":{"command":"docs-mcp"}}}"#;
    let original_hooks = r#"{"version":1,"hooks":{"afterFileEdit":[{"command":"format"}]}}"#;
    home.write(".cursor/mcp.json", original_mcp);
    home.write(".cursor/hooks.json", original_hooks);
    home.write(
        ".cursor/rules/local.mdc",
        "---\nalwaysApply: true\n---\nKeep this rule.\n",
    );
    let starting = [
        ".cursor/mcp.json",
        ".cursor/hooks.json",
        ".cursor/rules/local.mdc",
    ]
    .map(|path| (path, std::fs::read(home.path().join(path)).unwrap()));

    let mut manifest = Manifest::default();
    let (plan, entries, _) =
        installer::plan_install(home.path(), Path::new(AXL), &manifest).unwrap();
    apply(&plan, datetime!(2026-12-03 12:00:00 UTC)).unwrap();
    for entry in entries {
        manifest.record(entry);
    }

    let mcp: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.path().join(".cursor/mcp.json")).unwrap())
            .unwrap();
    assert_eq!(mcp["mcpServers"]["docs"]["command"], "docs-mcp");
    assert_eq!(mcp["mcpServers"]["axle"]["command"], AXL);
    assert_eq!(
        mcp["mcpServers"]["axle"]["args"],
        serde_json::json!(["bridge", "--harness", "cursor"])
    );

    let hooks: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.path().join(".cursor/hooks.json")).unwrap())
            .unwrap();
    assert_eq!(hooks["version"], 1);
    assert_eq!(hooks["hooks"]["afterFileEdit"][0]["command"], "format");
    for event in ["sessionStart", "stop", "sessionEnd"] {
        assert!(hooks["hooks"][event].is_array(), "missing {event}: {hooks}");
    }
    assert_eq!(
        hooks["hooks"]["sessionStart"][0]["command"],
        format!("{AXL} hook session-start --harness cursor")
    );
    assert_eq!(
        hooks["hooks"]["sessionEnd"][0]["command"],
        format!("{AXL} hook session-end --harness cursor")
    );
    assert_eq!(hooks["hooks"]["stop"][0]["loop_limit"], 25);
    let rules = std::fs::read_to_string(home.path().join(".cursor/rules/axle.mdc")).unwrap();
    assert!(
        rules.starts_with("---\ndescription: Axle agent instructions\nalwaysApply: true\n---\n")
    );
    assert!(rules.contains("# >>> axle >>>"));

    let (again, _, _) = installer::plan_install(home.path(), Path::new(AXL), &manifest).unwrap();
    assert!(again.edits.iter().all(|edit| edit.before == edit.after));
    let uninstall = installer::plan_uninstall(home.path(), &manifest).unwrap();
    apply(&uninstall, datetime!(2026-12-03 12:30:00 UTC)).unwrap();
    for (rel, bytes) in starting {
        let restored = std::fs::read(home.path().join(rel)).unwrap();
        if rel.ends_with(".json") {
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&restored).unwrap(),
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
                "restored configuration differs: {rel}"
            );
        } else {
            assert_eq!(restored, bytes, "restored file differs: {rel}");
        }
    }
}

#[test]
fn cursor_uninstall_preserves_version_when_user_hooks_remain() {
    let home = Temp::new();
    let mut manifest = Manifest::default();
    let (plan, entries, _) =
        installer::plan_install(home.path(), Path::new(AXL), &manifest).unwrap();
    apply(&plan, datetime!(2026-12-03 12:00:00 UTC)).unwrap();
    for entry in entries {
        manifest.record(entry);
    }

    let hooks_path = home.path().join(".cursor/hooks.json");
    let mut hooks: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&hooks_path).unwrap()).unwrap();
    hooks["hooks"]["afterFileEdit"] = serde_json::json!([{"command":"format"}]);
    std::fs::write(&hooks_path, serde_json::to_vec(&hooks).unwrap()).unwrap();

    let uninstall = installer::plan_uninstall(home.path(), &manifest).unwrap();
    apply(&uninstall, datetime!(2026-12-03 12:30:00 UTC)).unwrap();

    let hooks: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&hooks_path).unwrap()).unwrap();
    assert_eq!(hooks["version"], 1);
    assert_eq!(hooks["hooks"]["afterFileEdit"][0]["command"], "format");
    assert!(hooks["hooks"]["sessionStart"].is_null());
    assert!(hooks["hooks"]["stop"].is_null());
    assert!(hooks["hooks"]["sessionEnd"].is_null());
}

#[test]
fn cursor_uninstall_removes_empty_created_hooks_file() {
    let home = Temp::new();
    let mut manifest = Manifest::default();
    let (plan, entries, _) =
        installer::plan_install(home.path(), Path::new(AXL), &manifest).unwrap();
    apply(&plan, datetime!(2026-12-03 12:00:00 UTC)).unwrap();
    for entry in entries {
        manifest.record(entry);
    }

    let uninstall = installer::plan_uninstall(home.path(), &manifest).unwrap();
    apply(&uninstall, datetime!(2026-12-03 12:30:00 UTC)).unwrap();

    assert!(!home.path().join(".cursor/hooks.json").exists());
}

#[test]
fn cursor_stop_returns_followup_message() {
    let output = cursor::output(
        Event::Stop,
        Some(r#"{"decision":"block","reason":"[axl wake] read your inbox"}"#),
    );
    let json: serde_json::Value = serde_json::from_str(output.as_deref().unwrap()).unwrap();
    assert_eq!(json["followup_message"], "[axl wake] read your inbox");
    assert!(json.get("decision").is_none());
}

#[test]
fn cursor_session_start_normalizes_session_identity_and_output() {
    let input = cursor::stdin(
        r#"{"conversation_id":"conversation-1","workspace_roots":["/work/project"],"source":"startup"}"#,
    );
    let input: serde_json::Value = serde_json::from_str(&input).unwrap();
    assert_eq!(input["session_id"], "conversation-1");
    assert_eq!(input["cwd"], "/work/project");
    let continued = cursor::stdin(r#"{"conversation_id":"conversation-1","loop_count":2}"#);
    let continued: serde_json::Value = serde_json::from_str(&continued).unwrap();
    assert_eq!(continued["stop_hook_active"], true);

    let output = cursor::output(
        Event::SessionStart,
        Some(
            r#"{"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":"Axle rules"}}"#,
        ),
    );
    let output: serde_json::Value = serde_json::from_str(output.as_deref().unwrap()).unwrap();
    assert_eq!(output["additional_context"], "Axle rules");
    assert_eq!(
        HookHarness::from_args(&["--harness=cursor".into()]),
        HookHarness::Cursor
    );
}
