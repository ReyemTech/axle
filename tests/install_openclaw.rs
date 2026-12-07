use std::path::{Path, PathBuf};

use axle::install::{Harness, Manifest, apply, openclaw as installer};
use serde_json::{Value, json};
use time::macros::datetime;

const AXL: &str = "/opt/axl/bin/axl";
const CONFIG: &str = ".openclaw/openclaw.json";

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("axl-openclaw-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&root).unwrap();
        Self(root)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn file(&self) -> PathBuf {
        self.0.join(CONFIG)
    }

    fn write(&self, text: &str) {
        std::fs::create_dir_all(self.file().parent().unwrap()).unwrap();
        std::fs::write(self.file(), text).unwrap();
    }

    fn read(&self) -> String {
        std::fs::read_to_string(self.file()).unwrap()
    }

    fn backups(&self) -> Vec<String> {
        std::fs::read_dir(self.file().parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| n.starts_with("openclaw.json.axl-backup-"))
            .collect()
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn install(home: &Temp, manifest: &mut Manifest) -> Vec<String> {
    let (plan, entries, adopted) =
        installer::plan_install_at(&home.file(), Path::new(AXL), manifest).unwrap();
    assert!(
        plan.notes.iter().any(|n| n == installer::PULL_ONLY_NOTE),
        "{:?}",
        plan.notes
    );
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

/// The JSON5 text as a value, through the same parser OpenClaw's syntax needs.
fn json5(text: &str) -> Value {
    jsonc_parser::cst::CstRootNode::parse(text, &Default::default())
        .unwrap()
        .to_serde_value()
        .unwrap()
}

fn axle() -> Value {
    json!({"command": AXL, "args": ["bridge", "--harness", "openclaw"]})
}

#[test]
fn install_openclaw_round_trip() {
    let home = Temp::new();
    let config = "{\n  \"gateway\": {\"port\": 18789},\n  \"mcp\": {\n    \"servers\": {\n      \"docs\": {\"command\": \"uvx\", \"args\": [\"mcp-server-fetch\"]}\n    }\n  }\n}\n";
    home.write(config);

    let mut manifest = Manifest::default();
    let adopted = install(&home, &mut manifest);
    assert!(adopted.is_empty(), "{adopted:?}");
    let parsed: Value = serde_json::from_str(&home.read()).unwrap();
    assert_eq!(parsed["gateway"]["port"], 18789);
    assert_eq!(parsed["mcp"]["servers"]["docs"]["command"], "uvx");
    assert_eq!(parsed["mcp"]["servers"]["axle"], axle());
    assert_eq!(home.backups().len(), 1, "one timestamped backup");

    // A re-run changes nothing.
    let (again, _, _) =
        installer::plan_install_at(&home.file(), Path::new(AXL), &manifest).unwrap();
    assert!(again.edits.iter().all(|e| e.before == e.after));

    uninstall(&home, &manifest);
    assert_eq!(home.read(), config);
}

#[test]
fn openclaw_json5_keeps_comments_and_syntax() {
    let home = Temp::new();
    let config = r#"// OpenClaw config
{
  agents: { defaults: { workspace: '~/.openclaw/workspace' } }, // single quotes
  /* block comment */
  port: 0x4965,
  ratio: .5,
}
"#;
    home.write(config);
    let mut manifest = Manifest::default();
    install(&home, &mut manifest);

    let text = home.read();
    for kept in [
        "// OpenClaw config",
        "'~/.openclaw/workspace'",
        "// single quotes",
        "/* block comment */",
        "0x4965",
    ] {
        assert!(text.contains(kept), "{kept} lost:\n{text}");
    }
    let parsed = json5(&text);
    assert_eq!(parsed["port"], 0x4965);
    assert_eq!(parsed["mcp"]["servers"]["axle"], axle());

    uninstall(&home, &manifest);
    assert_eq!(home.read(), config);
}

#[test]
fn openclaw_adopts_a_hand_made_entry_and_restores_it() {
    let home = Temp::new();
    let config = r#"{mcp: {servers: {axle: {command: 'axl', args: ['bridge']}}}}"#;
    home.write(config);
    let mut manifest = Manifest::default();
    let adopted = install(&home, &mut manifest);
    assert_eq!(adopted.len(), 1, "{adopted:?}");
    assert_eq!(json5(&home.read())["mcp"]["servers"]["axle"], axle());

    uninstall(&home, &manifest);
    assert_eq!(json5(&home.read()), json5(config));
}

#[test]
fn openclaw_uninstall_removes_what_install_created() {
    let home = Temp::new();
    let mut manifest = Manifest::default();
    install(&home, &mut manifest);
    assert_eq!(
        serde_json::from_str::<Value>(&home.read()).unwrap(),
        json!({"mcp": {"servers": {"axle": axle()}}})
    );
    uninstall(&home, &manifest);
    assert!(!home.file().exists(), "openclaw.json left behind");

    // `mcp` and `mcp.servers` install added go again; the user's keys stay.
    let home = Temp::new();
    home.write("{\n  \"gateway\": {}\n}\n");
    let mut manifest = Manifest::default();
    install(&home, &mut manifest);
    uninstall(&home, &manifest);
    assert_eq!(home.read(), "{\n  \"gateway\": {}\n}\n");
}

#[test]
fn openclaw_unparseable_or_odd_files_need_a_manual_step() {
    for (text, reason) in [
        ("{ mcp: { servers: ", "not valid JSON"),
        ("[1, 2]", "not a JSON object"),
        ("{mcp: 'x'}", "`mcp` is not an object"),
        ("{mcp: {servers: []}}", "`mcp.servers` is not an object"),
    ] {
        let home = Temp::new();
        home.write(text);
        let err = installer::plan_install_at(&home.file(), Path::new(AXL), &Manifest::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("manual step"), "{err}");
        assert!(err.contains(reason), "{text}: {err}");
        assert!(err.contains("\"--harness\""), "snippet missing: {err}");
        assert!(err.contains("\"openclaw\""), "snippet missing: {err}");
        assert_eq!(home.read(), text, "a refused file was changed");
    }
}

#[test]
fn openclaw_refresh_finds_the_recorded_config() {
    let home = Temp::new();
    let custom = home.path().join("cfg").join("oc.json5");
    std::fs::create_dir_all(custom.parent().unwrap()).unwrap();
    std::fs::write(&custom, "{}\n").unwrap();
    let (plan, entries, _) =
        installer::plan_install_at(&custom, Path::new(AXL), &Manifest::default()).unwrap();
    apply(&plan, datetime!(2026-12-06 12:00:00 UTC)).unwrap();
    let mut manifest = Manifest::default();
    for e in entries {
        manifest.record(e);
    }
    let dirs = installer::recorded_dirs(&manifest);
    assert_eq!(dirs, vec![custom.parent().unwrap().to_path_buf()]);
    let (again, _, _) = installer::plan_install_in(&dirs[0], Path::new(AXL), &manifest).unwrap();
    assert_eq!(again.edits.len(), 1);
    assert_eq!(again.edits[0].path, custom);
    assert_eq!(again.edits[0].before, again.edits[0].after);

    uninstall(&home, &manifest);
    assert_eq!(std::fs::read_to_string(&custom).unwrap(), "{}\n");
}

#[test]
fn openclaw_refresh_repairs_every_recorded_config_in_a_folder() {
    let home = Temp::new();
    let dir = home.path().join("cfg");
    std::fs::create_dir_all(&dir).unwrap();
    let a = dir.join("a.json5");
    let b = dir.join("b.json5");
    let mut manifest = Manifest::default();
    for file in [&a, &b] {
        std::fs::write(file, "{}\n").unwrap();
        let (plan, entries, _) =
            installer::plan_install_at(file, Path::new(AXL), &manifest).unwrap();
        apply(&plan, datetime!(2026-12-06 12:00:00 UTC)).unwrap();
        for e in entries {
            manifest.record(e);
        }
    }
    assert_eq!(installer::recorded_dirs(&manifest), vec![dir.clone()]);

    // Both entries go stale (another axl path); a refresh of the folder repairs both.
    for file in [&a, &b] {
        let text = std::fs::read_to_string(file)
            .unwrap()
            .replace(AXL, "/old/axl");
        std::fs::write(file, text).unwrap();
    }
    let (plan, entries, _) = installer::plan_install_in(&dir, Path::new(AXL), &manifest).unwrap();
    let mut paths: Vec<_> = plan.edits.iter().map(|e| e.path.clone()).collect();
    paths.sort();
    assert_eq!(paths, vec![a.clone(), b.clone()]);
    assert_eq!(
        plan.notes
            .iter()
            .filter(|n| *n == installer::PULL_ONLY_NOTE)
            .count(),
        1
    );
    apply(&plan, datetime!(2026-12-06 12:10:00 UTC)).unwrap();
    for e in entries {
        manifest.record(e);
    }
    for file in [&a, &b] {
        let text = std::fs::read_to_string(file).unwrap();
        assert_eq!(json5(&text)["mcp"]["servers"]["axle"], axle(), "{file:?}");
    }

    // Uninstall takes Axle out of both.
    uninstall(&home, &manifest);
    for file in [&a, &b] {
        assert_eq!(std::fs::read_to_string(file).unwrap(), "{}\n", "{file:?}");
    }
}

#[test]
fn openclaw_is_detected_named_and_pull_only() {
    let home = Temp::new();
    assert!(!Harness::Openclaw.detect(home.path(), None));
    std::fs::create_dir_all(home.path().join(".openclaw")).unwrap();
    assert!(Harness::Openclaw.detect(home.path(), None));
    assert_eq!(Harness::Openclaw.name(), "openclaw");
    assert!(Harness::Openclaw.pull_only());
    assert!(!Harness::Openclaw.never_woken());
}
