//! The GitHub Copilot CLI installer: `mcp-config.json`, `hooks/axle.json` and
//! `copilot-instructions.md` under `$COPILOT_HOME` (default `~/.copilot`). Install, a re-run
//! changing nothing, uninstall back to the original bytes; `$COPILOT_HOME`; files it must
//! hand back to the user.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use axle::install::{EditError, EntryKind, Manifest, Plan, apply, copilot};
use serde_json::{Value, json};
use time::macros::datetime;

const AXL: &str = "/opt/axl/bin/axl";
const START: &str = "# >>> axle >>>";

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let mut bytes = [0u8; 8];
        getrandom::fill(&mut bytes).unwrap();
        let suffix: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let dir = std::env::temp_dir().join(format!("axl-copilot-{suffix}"));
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

fn install(dir: &Path, manifest: &mut Manifest) -> Result<Plan, EditError> {
    let (plan, entries, _) = copilot::plan_install_in(dir, Path::new(AXL), manifest)?;
    apply(&plan, datetime!(2026-12-03 12:00:00 UTC)).unwrap();
    for e in entries {
        manifest.record(e);
    }
    Ok(plan)
}

fn uninstall(home: &Path, manifest: &Manifest) {
    let plan = copilot::plan_uninstall(home, manifest).unwrap();
    apply(&plan, datetime!(2026-12-03 12:30:00 UTC)).unwrap();
}

fn changes(plan: &Plan) -> bool {
    plan.edits.iter().any(|e| e.before != e.after)
}

/// Install, install again (changes nothing), uninstall: the home is as it started.
fn round_trip(home: &Temp, dir: &Path) {
    let start = tree(home.path());
    let mut m = Manifest::default();
    install(dir, &mut m).unwrap();
    let installed = tree(home.path());
    let again = install(dir, &mut m).unwrap();
    assert!(!changes(&again), "re-run changed something");
    assert_eq!(tree(home.path()), installed, "re-run rewrote a file");
    uninstall(home.path(), &m);
    assert_eq!(tree(home.path()), start, "uninstall did not restore");
}

#[test]
fn install_copilot_round_trip() {
    let home = Temp::new();
    let dir = home.path().join(".copilot");
    let mut m = Manifest::default();
    install(&dir, &mut m).unwrap();

    let mcp: Value = serde_json::from_str(&home.read(".copilot/mcp-config.json")).unwrap();
    assert_eq!(
        mcp["mcpServers"]["axle"],
        json!({"type": "local", "command": AXL, "args": ["bridge", "--harness", "copilot"], "tools": ["*"]})
    );
    let hooks: Value = serde_json::from_str(&home.read(".copilot/hooks/axle.json")).unwrap();
    assert_eq!(hooks["version"], 1);
    for (event, arg) in [
        ("sessionStart", "session-start"),
        ("postToolUse", "post-tool-use"),
        ("agentStop", "stop"),
    ] {
        let h = &hooks["hooks"][event][0];
        assert_eq!(h["type"], "command");
        assert_eq!(
            h["bash"],
            format!("{AXL} hook {arg} --harness copilot"),
            "{event}"
        );
        assert!(h["timeoutSec"].as_u64().unwrap() <= 30);
    }
    let md = home.read(".copilot/copilot-instructions.md");
    assert!(md.starts_with(START) && md.contains(axle::install::INSTRUCTIONS));
    for rel in [".copilot/mcp-config.json", ".copilot/hooks/axle.json"] {
        assert!(!home.read(rel).contains("token"), "{rel}");
    }
    drop(home);

    // From nothing.
    let home = Temp::new();
    round_trip(&home, &home.path().join(".copilot"));
    assert!(tree(home.path()).is_empty());

    // Over the user's own files: other servers and the instructions survive, byte for byte.
    let home = Temp::new();
    let config = "{\n  // mine\n  \"mcpServers\": {\n    \"docs\": { \"type\": \"local\", \"command\": \"docs-mcp\" }\n  },\n  \"tail\": 1\n}\n";
    home.write(".copilot/mcp-config.json", config);
    home.write(".copilot/copilot-instructions.md", "# Mine\n\nbe brief\n");
    home.write(
        ".copilot/hooks/other.json",
        "{\"version\":1,\"hooks\":{}}\n",
    );
    round_trip(&home, &home.path().join(".copilot"));
    assert_eq!(home.read(".copilot/mcp-config.json"), config);
    let mut m = Manifest::default();
    install(&home.path().join(".copilot"), &mut m).unwrap();
    let text = home.read(".copilot/mcp-config.json");
    for kept in ["// mine", "\"docs-mcp\"", "\"tail\": 1", "\"axle\""] {
        assert!(text.contains(kept), "lost {kept}\n{text}");
    }
    assert_eq!(
        home.read(".copilot/hooks/other.json"),
        "{\"version\":1,\"hooks\":{}}\n"
    );
}

#[test]
fn install_copilot_honours_copilot_home() {
    let home = Temp::new();
    let custom = home.path().join("elsewhere/copilot");
    assert_eq!(
        copilot::copilot_home(home.path(), Some(custom.to_str().unwrap())),
        custom
    );
    assert_eq!(
        copilot::copilot_home(home.path(), None),
        home.path().join(".copilot")
    );
    assert_eq!(
        copilot::copilot_home(home.path(), Some("  ")),
        home.path().join(".copilot")
    );
    assert_eq!(
        copilot::copilot_home(home.path(), Some("~/cp")),
        home.path().join("cp")
    );
    assert_eq!(
        copilot::copilot_home(home.path(), Some("rel/cp")),
        home.path().join("rel/cp")
    );

    let mut m = Manifest::default();
    install(&custom, &mut m).unwrap();
    let files = tree(home.path());
    assert!(
        files.contains_key("elsewhere/copilot/mcp-config.json"),
        "{files:?}"
    );
    assert!(files.contains_key("elsewhere/copilot/hooks/axle.json"));
    assert!(files.contains_key("elsewhere/copilot/copilot-instructions.md"));
    assert!(!home.path().join(".copilot").exists());
    // Uninstall works from the manifest, whatever `$COPILOT_HOME` says by then.
    uninstall(home.path(), &m);
    assert!(tree(home.path()).is_empty());
}

#[test]
fn install_copilot_invalid_json_needs_manual() {
    // A config that does not parse is never rewritten.
    let home = Temp::new();
    let dir = home.path().join(".copilot");
    home.write(".copilot/mcp-config.json", "{ \"mcpServers\": \n");
    let err = install(&dir, &mut Manifest::default()).unwrap_err();
    let EditError::NeedsManual { snippet, file, .. } = err else {
        panic!("expected NeedsManual");
    };
    assert!(file.ends_with("mcp-config.json"));
    assert!(snippet.contains("\"--harness\"") && snippet.contains("copilot"));
    assert_eq!(
        home.read(".copilot/mcp-config.json"),
        "{ \"mcpServers\": \n"
    );

    // `mcpServers` of the wrong shape.
    let home = Temp::new();
    home.write(".copilot/mcp-config.json", "{\"mcpServers\": []}\n");
    let err = install(&home.path().join(".copilot"), &mut Manifest::default()).unwrap_err();
    assert!(matches!(err, EditError::NeedsManual { .. }));

    // An unreadable hooks file of ours.
    let home = Temp::new();
    home.write(".copilot/hooks/axle.json", "not json");
    let err = install(&home.path().join(".copilot"), &mut Manifest::default()).unwrap_err();
    let EditError::NeedsManual { snippet, .. } = err else {
        panic!("expected NeedsManual");
    };
    assert!(snippet.contains("agentStop"));
    assert_eq!(home.read(".copilot/hooks/axle.json"), "not json");
}

#[test]
fn install_copilot_adopts_a_handmade_entry() {
    let home = Temp::new();
    let dir = home.path().join(".copilot");
    home.write(
        ".copilot/mcp-config.json",
        "{\"mcpServers\":{\"axle\":{\"command\":\"axl\",\"args\":[\"bridge\"]}}}\n",
    );
    home.write(".copilot/hooks/axle.json", "{\"version\":1,\"hooks\":{}}\n");
    let mut m = Manifest::default();
    install(&dir, &mut m).unwrap();
    let adopted: Vec<_> = m
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::Adopted)
        .map(|e| e.key.as_str())
        .collect();
    assert_eq!(adopted, ["mcpServers.axle", "hooks"]);
    let mcp: Value = serde_json::from_str(&home.read(".copilot/mcp-config.json")).unwrap();
    assert_eq!(mcp["mcpServers"]["axle"]["args"][2], "copilot");
    let hooks: Value = serde_json::from_str(&home.read(".copilot/hooks/axle.json")).unwrap();
    assert!(hooks["hooks"]["agentStop"].is_array());
}
