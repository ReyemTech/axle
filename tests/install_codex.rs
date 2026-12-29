use crate::common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use axle::client::AxlDir;
use axle::install::codex::{
    delegation_hooks, multi_agent_status, plan_install, plan_launcher, plan_uninstall,
    sandbox_roots,
};
use axle::install::{EditError, Manifest, Plan, apply, render_diff};
use time::macros::datetime;

const AXL: &str = "/opt/axl/bin/axl";
const CASES: [&str; 5] = ["empty", "unrelated", "comments", "handmade", "inline_table"];
const START: &str = "# >>> axle >>>";
const END: &str = "# <<< axle <<<";

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let mut bytes = [0u8; 8];
        getrandom::fill(&mut bytes).unwrap();
        let suffix: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let dir = std::env::temp_dir().join(format!("axl-codex-{suffix}"));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fixture(case: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/harness/codex")
        .join(case)
        .join("before")
}

fn copy_tree(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for e in std::fs::read_dir(src).unwrap() {
        let e = e.unwrap();
        let name = e.file_name();
        if name == ".gitkeep" {
            continue;
        }
        if e.file_type().unwrap().is_dir() {
            copy_tree(&e.path(), &dst.join(&name));
        } else {
            std::fs::copy(e.path(), dst.join(&name)).unwrap();
        }
    }
}

/// Every regular file under `root` (backups skipped), relative path -> text.
fn tree(root: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        if !dir.is_dir() {
            return;
        }
        for e in std::fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let name = e.file_name().into_string().unwrap();
            if name.contains(".axl-backup-") || name == ".gitkeep" {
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

fn home_for(case: &str) -> Temp {
    let t = Temp::new();
    copy_tree(&fixture(case), t.path());
    t
}

fn install_with(
    home: &Path,
    axl: &str,
    manifest: &mut Manifest,
) -> Result<(Plan, Vec<String>), EditError> {
    let (plan, entries, adopted) = plan_install(home, Path::new(axl), manifest, false)?;
    apply(&plan, datetime!(2026-11-27 12:00:00 UTC)).unwrap();
    for e in entries {
        manifest.record(e);
    }
    Ok((plan, adopted))
}

fn install(home: &Path, manifest: &mut Manifest) -> Result<(Plan, Vec<String>), EditError> {
    install_with(home, AXL, manifest)
}

fn config(home: &Path) -> String {
    std::fs::read_to_string(home.join(".codex/config.toml")).unwrap()
}

fn parsed(text: &str) -> toml::Value {
    toml::from_str(text).unwrap_or_else(|e| panic!("not valid TOML: {e}\n{text}"))
}

#[test]
fn empty_creates_config_and_agents_md() {
    let home = home_for("empty");
    let mut m = Manifest::default();
    install(home.path(), &mut m).unwrap();
    let cfg = config(home.path());
    assert!(
        cfg.starts_with(&format!(
            "[mcp_servers.axle]\ncommand = \"{AXL}\"\nargs = [\"bridge\", \"--harness\", \"codex\"]\n\n[features]\nmulti_agent_v2 = true\n\n{START}\n"
        )),
        "{cfg}"
    );
    let v = parsed(&cfg);
    assert_eq!(v["mcp_servers"]["axle"]["command"].as_str(), Some(AXL));
    // No token or server URL in Codex config.
    assert!(
        !cfg.contains("AXL_SERVER_URL") && !cfg.contains("token"),
        "{cfg}"
    );
    let agents = std::fs::read_to_string(home.path().join(".codex/AGENTS.md")).unwrap();
    assert!(agents.starts_with(START) && agents.contains(axle::install::INSTRUCTIONS));
    assert!(agents.trim_end().ends_with(END));
    // The only files are the two Codex files.
    assert_eq!(
        tree(home.path()).keys().cloned().collect::<Vec<_>>(),
        [".codex/AGENTS.md", ".codex/config.toml"]
    );
}

#[test]
fn unrelated_tables_and_comments_survive() {
    let home = home_for("unrelated");
    let before = config(home.path());
    let agents_before = std::fs::read_to_string(home.path().join(".codex/AGENTS.md")).unwrap();
    let mut m = Manifest::default();
    install(home.path(), &mut m).unwrap();
    let after = config(home.path());
    // Everything the user wrote is byte-identical and in the same place: dropping what
    // axl added gives the original back.
    let added_table = format!(
        "[mcp_servers.axle]\ncommand = \"{AXL}\"\nargs = [\"bridge\", \"--harness\", \"codex\"]\n\n"
    );
    assert!(after.contains(&added_table), "{after}");
    let start = after.find(START).unwrap();
    let without = after[..start].trim_end().to_string() + "\n";
    assert_eq!(
        without
            .replacen(&added_table, "", 1)
            .replacen("multi_agent_v2 = true\n", "", 1),
        before
    );
    let agents = std::fs::read_to_string(home.path().join(".codex/AGENTS.md")).unwrap();
    assert!(agents.starts_with(&agents_before));
    let backups: Vec<_> = std::fs::read_dir(home.path().join(".codex"))
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".axl-backup-")
        })
        .collect();
    assert_eq!(backups.len(), 2, "one backup per changed existing file");

    let home = home_for("comments");
    let before = config(home.path());
    let mut m = Manifest::default();
    install(home.path(), &mut m).unwrap();
    let after = config(home.path());
    for kept in [
        "# hand-edited Codex config\nmodel = \"gpt-5\"   # keep this one\n",
        "# --- servers ---\n[mcp_servers.docs]\ncommand = \"docs-mcp\"   # docs server\nargs = [\"--stdio\"]\n",
        "# notify me\nnotify = [\"notify-send\", \"codex\"]\n",
        "[features]\nweb_search = true  # trailing comment\n",
    ] {
        assert!(after.contains(kept), "lost {kept:?} in\n{after}");
        assert!(before.contains(kept));
    }
    // The key order outside the axle table is unchanged.
    let pos = |t: &str, s: &str| t.find(s).unwrap_or_else(|| panic!("{s} in {t}"));
    assert!(pos(&after, "model =") < pos(&after, "notify ="));
    assert!(pos(&after, "notify =") < pos(&after, "[mcp_servers.docs]"));
    assert!(pos(&after, "[mcp_servers.docs]") < pos(&after, "[features]"));
}

#[test]
fn handmade_axle_table_adopted_and_url_moved() {
    let home = home_for("handmade");
    let mut m = Manifest::default();
    let (plan, adopted) = install(home.path(), &mut m).unwrap();
    let joined = adopted.join("\n");
    assert!(
        adopted.iter().any(|a| a.contains("mcp_servers.axle")),
        "{joined}"
    );
    assert!(adopted.iter().any(|a| a.contains("hooks.SessionStart")));
    assert!(adopted.iter().any(|a| a.contains("hooks.Stop")));
    assert_eq!(adopted.len(), 3, "{joined}");
    assert!(
        plan.notes.iter().any(|n| n.contains("EXTRA")),
        "dropped env is called out: {:?}",
        plan.notes
    );
    let cfg = axle::client::load_config(&AxlDir::new(home.path())).unwrap();
    assert_eq!(cfg.server_url.as_deref(), Some("http://100.64.0.10:7420"));
    let after = config(home.path());
    assert!(!after.contains("AXL_SERVER_URL"), "{after}");
    assert!(!after.contains("/old/path/axl"));
    assert!(after.contains("[mcp_servers.other]\ncommand = \"other-mcp\"\n"));
    assert!(after.contains("echo my own hook"), "user hook kept");
    assert!(after.contains("matcher = \"startup\""));
    assert!(!after.contains("command = \"axl hook session-start\""));
    assert!(!after.contains("/usr/local/bin/axl hook stop"));
    assert_eq!(
        after.matches("hook session-start --harness codex").count(),
        1
    );
    assert_eq!(after.matches("hook stop --harness codex").count(), 1);
    let v = parsed(&after);
    assert_eq!(v["mcp_servers"]["axle"]["command"].as_str(), Some(AXL));
    // The originals are in the manifest.
    let orig = m
        .entries
        .iter()
        .find(|e| e.key == "mcp_servers.axle")
        .and_then(|e| e.original.clone())
        .unwrap();
    assert_eq!(orig["env"]["AXL_SERVER_URL"], "http://100.64.0.10:7420");
    assert_eq!(orig["command"], "/old/path/axl");
    let hook = m
        .entries
        .iter()
        .find(|e| e.key == "hooks.Stop")
        .and_then(|e| e.original.clone())
        .unwrap();
    assert_eq!(hook[0]["command"], "/usr/local/bin/axl hook stop");

    // Comments case: the adopted table's comments go, the rest stays.
    let home = home_for("comments");
    let mut m = Manifest::default();
    install(home.path(), &mut m).unwrap();
    let after = config(home.path());
    assert!(!after.contains("AXL_SERVER_URL") && !after.contains("old hand-made"));
    assert!(after.contains("# notify me") && after.contains("# docs server"));
    let cfg = axle::client::load_config(&AxlDir::new(home.path())).unwrap();
    assert_eq!(cfg.server_url.as_deref(), Some("http://100.64.0.10:7420"));
    assert_eq!(
        parsed(&after)["mcp_servers"]["axle"]["command"].as_str(),
        Some(AXL)
    );
}

#[test]
fn hooks_block_written() {
    let home = home_for("unrelated");
    let mut m = Manifest::default();
    let (plan, _) = install(home.path(), &mut m).unwrap();
    let cfg = config(home.path());
    let block: String = {
        let start = cfg.find(START).expect("start marker");
        let end = cfg.find(END).expect("end marker");
        cfg[start..end + END.len()].to_string()
    };
    assert_eq!(cfg.matches(START).count(), 1);
    assert_eq!(cfg.matches(END).count(), 1);
    let v = parsed(&cfg);
    for (event, arg) in [
        ("SessionStart", "session-start"),
        ("PostToolUse", "post-tool-use"),
        ("Stop", "stop"),
        ("SessionEnd", "session-end"),
    ] {
        assert!(block.contains(&format!("[[hooks.{event}]]")), "{event}");
        let groups = v["hooks"][event].as_array().unwrap();
        assert_eq!(groups.len(), 1, "{event}");
        let h = &groups[0]["hooks"].as_array().unwrap()[0];
        assert_eq!(h["type"].as_str(), Some("command"));
        assert_eq!(
            h["command"].as_str().unwrap(),
            format!("{AXL} hook {arg} --harness codex")
        );
        let want = if event == "SessionEnd" { 3 } else { 10 };
        assert_eq!(h["timeout"].as_integer(), Some(want), "{event}");
    }
    assert_eq!(v["hooks"].as_table().unwrap().len(), 4, "no other events");
    assert!(
        plan.notes
            .iter()
            .any(|n| n.contains("Codex asks you to trust new hooks on its next start")),
        "{:?}",
        plan.notes
    );

    // Idempotent: a re-run changes nothing and adds no note.
    let before = tree(home.path());
    let (plan, entries, adopted) = plan_install(home.path(), Path::new(AXL), &m, false).unwrap();
    assert_eq!(render_diff(&plan), "");
    assert!(plan.notes.is_empty(), "{:?}", plan.notes);
    assert!(adopted.is_empty());
    for e in entries {
        m.record(e);
    }
    apply(&plan, datetime!(2026-11-27 12:05:00 UTC)).unwrap();
    assert_eq!(tree(home.path()), before);

    // Uninstall removes the block byte-exactly.
    let plan = plan_uninstall(home.path(), &m).unwrap();
    apply(&plan, datetime!(2026-11-27 12:10:00 UTC)).unwrap();
    assert_eq!(
        std::fs::read_to_string(home.path().join(".codex/config.toml")).unwrap(),
        std::fs::read_to_string(fixture("unrelated").join(".codex/config.toml")).unwrap()
    );
}

#[test]
fn rerun_produces_empty_plan() {
    for case in CASES {
        let home = home_for(case);
        let mut m = Manifest::default();
        let first = install(home.path(), &mut m);
        let Ok(_) = first else {
            // inline_table may ask for a manual step; then nothing was written.
            assert_eq!(case, "inline_table");
            continue;
        };
        let before = tree(home.path());
        let (plan, entries, adopted) =
            plan_install(home.path(), Path::new(AXL), &m, false).unwrap();
        assert_eq!(render_diff(&plan), "", "{case}");
        assert!(adopted.is_empty(), "{case}: {adopted:?}");
        for e in entries {
            m.record(e);
        }
        apply(&plan, datetime!(2026-11-27 12:05:00 UTC)).unwrap();
        assert_eq!(tree(home.path()), before, "{case}");
    }
}

#[test]
fn moved_binary_is_rewritten_in_place() {
    let home = home_for("unrelated");
    let mut m = Manifest::default();
    install(home.path(), &mut m).unwrap();
    let (_, adopted) = install_with(home.path(), "/usr/local/bin/axl", &mut m).unwrap();
    assert!(adopted.is_empty(), "our own entries are not adoptions");
    let cfg = config(home.path());
    assert!(!cfg.contains(AXL), "old path left behind:\n{cfg}");
    assert_eq!(cfg.matches("/usr/local/bin/axl").count(), 5);
    assert!(cfg.trim_end().ends_with(END), "block stayed last:\n{cfg}");
    let (again, _, _) =
        plan_install(home.path(), Path::new("/usr/local/bin/axl"), &m, false).unwrap();
    assert_eq!(render_diff(&again), "");
}

#[test]
fn awkward_binary_path_is_quoted_for_the_shell() {
    let home = home_for("empty");
    let mut m = Manifest::default();
    install_with(home.path(), "/Users/a b/bin/axl", &mut m).unwrap();
    let v = parsed(&config(home.path()));
    assert_eq!(
        v["hooks"]["Stop"][0]["hooks"][0]["command"].as_str(),
        Some("'/Users/a b/bin/axl' hook stop --harness codex")
    );
    assert_eq!(
        v["mcp_servers"]["axle"]["command"].as_str(),
        Some("/Users/a b/bin/axl")
    );
}

#[test]
fn uninstall_restores_original() {
    for case in ["empty", "unrelated"] {
        let home = home_for(case);
        let mut m = Manifest::default();
        install(home.path(), &mut m).unwrap();
        let plan = plan_uninstall(home.path(), &m).unwrap();
        apply(&plan, datetime!(2026-11-27 12:10:00 UTC)).unwrap();
        let want: BTreeMap<String, String> = tree(&fixture(case));
        assert_eq!(tree(home.path()), want, "{case}");
    }
}

#[test]
fn uninstall_after_adoption_removes_managed_form_only() {
    let home = home_for("handmade");
    let mut m = Manifest::default();
    install(home.path(), &mut m).unwrap();
    assert!(config(home.path()).contains("hook session-end"));
    let plan = plan_uninstall(home.path(), &m).unwrap();
    apply(&plan, datetime!(2026-11-27 12:10:00 UTC)).unwrap();
    let after = config(home.path());
    assert!(!after.contains("axle") && !after.contains(START), "{after}");
    assert!(!after.contains("session-end"), "{after}");
    assert!(!after.contains("axl hook"));
    assert!(after.contains("[mcp_servers.other]") && after.contains("echo my own hook"));
    assert!(after.contains("model = \"gpt-5\""));
    parsed(&after);
}

#[test]
fn codex_unusual_shape_inline_table() {
    let home = home_for("inline_table");
    let before = config(home.path());
    let mut m = Manifest::default();
    match install(home.path(), &mut m) {
        Ok(_) => {
            let after = config(home.path());
            let v = parsed(&after);
            assert_eq!(
                v["mcp_servers"]["other"]["command"].as_str(),
                Some("other-mcp")
            );
            assert_eq!(v["mcp_servers"]["other"]["args"][0].as_str(), Some("a"));
            assert_eq!(v["mcp_servers"]["axle"]["command"].as_str(), Some(AXL));
            assert!(after.contains("model = \"gpt-5\""));
            let plan = plan_uninstall(home.path(), &m).unwrap();
            apply(&plan, datetime!(2026-11-27 12:10:00 UTC)).unwrap();
            let v = parsed(&config(home.path()));
            assert!(v["mcp_servers"].get("axle").is_none());
            assert_eq!(
                v["mcp_servers"]["other"]["command"].as_str(),
                Some("other-mcp")
            );
        }
        Err(EditError::NeedsManual { .. }) => {
            assert_eq!(config(home.path()), before, "nothing written");
        }
        Err(e) => panic!("{e}"),
    }
}

#[test]
fn hooks_shape_conflicts_need_a_manual_step() {
    for text in [
        "hooks = { SessionStart = [] }\n",
        "[hooks]\nSessionStart = [{ hooks = [] }]\n",
        "mcp_servers = 3\n",
        "this is = not toml [\n",
    ] {
        let home = Temp::new();
        std::fs::create_dir_all(home.path().join(".codex")).unwrap();
        std::fs::write(home.path().join(".codex/config.toml"), text).unwrap();
        let err =
            plan_install(home.path(), Path::new(AXL), &Manifest::default(), false).unwrap_err();
        match err {
            EditError::NeedsManual { file, snippet, .. } => {
                assert!(file.ends_with(".codex/config.toml"), "{text:?}");
                assert!(!snippet.is_empty());
            }
            e => panic!("{text:?}: {e}"),
        }
        assert_eq!(config(home.path()), text, "never rewritten");
    }
}

#[test]
fn orphan_marker_needs_a_manual_step() {
    for file in ["config.toml", "AGENTS.md"] {
        let home = Temp::new();
        std::fs::create_dir_all(home.path().join(".codex")).unwrap();
        let text = format!("model = \"x\"\n{START}\nhalf a block\n");
        let other = if file == "config.toml" {
            "AGENTS.md"
        } else {
            "config.toml"
        };
        let _ = other;
        std::fs::write(home.path().join(".codex").join(file), &text).unwrap();
        let err =
            plan_install(home.path(), Path::new(AXL), &Manifest::default(), false).unwrap_err();
        let EditError::NeedsManual { reason, .. } = err else {
            panic!("{file}")
        };
        assert!(reason.contains("no matching"), "{reason}");
        assert_eq!(
            std::fs::read_to_string(home.path().join(".codex").join(file)).unwrap(),
            text
        );
    }
}

// ---------------------------------------------------------------- sandbox writable_roots

/// Makes `~/.cargo` and Axle's cargo cache root in `home`, and returns the roots install adds.
fn cargo_dirs(home: &Path) -> Vec<String> {
    std::fs::create_dir_all(home.join(".cargo")).unwrap();
    std::fs::create_dir_all(home.join(".cache/axle/cargo")).unwrap();
    let roots: Vec<String> = sandbox_roots(home)
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    assert!(roots.contains(&home.join(".cargo").to_string_lossy().into_owned()));
    roots
}

fn writable_roots(home: &Path) -> Vec<String> {
    parsed(&config(home))["sandbox_workspace_write"]["writable_roots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect()
}

#[test]
fn writable_roots_added_to_an_empty_config_and_removed_again() {
    let home = home_for("empty");
    let roots = cargo_dirs(home.path());
    let mut m = Manifest::default();
    let (plan, _) = install(home.path(), &mut m).unwrap();
    assert_eq!(writable_roots(home.path()), roots);
    assert!(
        plan.notes.iter().any(|n| n.contains("sandbox")),
        "{:?}",
        plan.notes
    );
    // Re-running changes nothing and records nothing new.
    let first = config(home.path());
    let count = m.entries.len();
    install(home.path(), &mut m).unwrap();
    assert_eq!(config(home.path()), first);
    assert_eq!(m.entries.len(), count);
    let plan = plan_uninstall(home.path(), &m).unwrap();
    apply(&plan, datetime!(2026-11-27 12:10:00 UTC)).unwrap();
    assert!(!home.path().join(".codex/config.toml").exists());
}

#[test]
fn writable_roots_merge_with_the_users_and_uninstall_keeps_them() {
    let home = home_for("empty");
    let roots = cargo_dirs(home.path());
    let mine = home.path().join(".cargo").to_string_lossy().into_owned();
    std::fs::create_dir_all(home.path().join(".codex")).unwrap();
    let before = format!(
        "[sandbox_workspace_write]\nnetwork_access = true\nwritable_roots = [\"/srv/mine\", \"{mine}\"]  # keep\n"
    );
    std::fs::write(home.path().join(".codex/config.toml"), &before).unwrap();
    let mut m = Manifest::default();
    install(home.path(), &mut m).unwrap();
    let got = writable_roots(home.path());
    assert_eq!(&got[..2], ["/srv/mine", mine.as_str()]);
    for r in &roots {
        assert_eq!(got.iter().filter(|g| *g == r).count(), 1, "{got:?}");
    }
    // `~/.cargo` was the user's, so only the cache root is recorded.
    let recorded: Vec<_> = m
        .entries
        .iter()
        .filter(|e| e.key.starts_with("sandbox_workspace_write.writable_roots:"))
        .collect();
    assert_eq!(recorded.len(), roots.len() - 1);
    let plan = plan_uninstall(home.path(), &m).unwrap();
    apply(&plan, datetime!(2026-11-27 12:10:00 UTC)).unwrap();
    let after = config(home.path());
    assert_eq!(writable_roots(home.path()), ["/srv/mine", mine.as_str()]);
    assert!(after.contains("network_access = true"), "{after}");
}

// ---------------------------------------------------------------- multi-agent v2

const MA_KEY: &str = "features.multi_agent_v2";

fn ma_entries(m: &Manifest) -> usize {
    m.entries.iter().filter(|e| e.key == MA_KEY).count()
}

#[test]
fn multi_agent_v2_turned_on_and_off_again() {
    // No `[features]` table: install adds one with the key, uninstall takes both out.
    let home = home_for("empty");
    let mut m = Manifest::default();
    install(home.path(), &mut m).unwrap();
    let v = parsed(&config(home.path()));
    assert_eq!(v["features"]["multi_agent_v2"].as_bool(), Some(true));
    assert_eq!(ma_entries(&m), 1);
    assert_eq!(multi_agent_status(home.path(), &m), "on (set by axl)");
    let plan = plan_uninstall(home.path(), &m).unwrap();
    apply(&plan, datetime!(2026-11-27 12:10:00 UTC)).unwrap();
    assert_eq!(tree(home.path()), tree(&fixture("empty")));

    // An existing `[features]` table keeps its other keys and comments both ways.
    let home = home_for("comments");
    let mut m = Manifest::default();
    install(home.path(), &mut m).unwrap();
    let after = config(home.path());
    assert!(
        after
            .contains("[features]\nweb_search = true  # trailing comment\nmulti_agent_v2 = true\n"),
        "{after}"
    );
    let plan = plan_uninstall(home.path(), &m).unwrap();
    apply(&plan, datetime!(2026-11-27 12:10:00 UTC)).unwrap();
    let after = config(home.path());
    assert!(!after.contains("multi_agent_v2"), "{after}");
    assert!(after.contains("[features]\nweb_search = true  # trailing comment"));
}

/// An install from before this setting ends with the managed hooks block and has no
/// `[features]`: the table install adds must land outside that block, or the block's rewrite
/// drops it again.
#[test]
fn multi_agent_v2_survives_an_upgrade_over_the_hooks_block() {
    let home = home_for("empty");
    let mut m = Manifest::default();
    install(home.path(), &mut m).unwrap();
    // Recreate the older install: no `[features]` table, no record of it.
    let file = home.path().join(".codex/config.toml");
    let old = config(home.path()).replace("[features]\nmulti_agent_v2 = true\n", "");
    assert!(!old.contains("multi_agent_v2"), "{old}");
    std::fs::write(&file, &old).unwrap();
    m.entries.retain(|e| e.key != "features.multi_agent_v2");

    install(home.path(), &mut m).unwrap();
    let after = config(home.path());
    let v = parsed(&after);
    assert_eq!(
        v["features"]["multi_agent_v2"].as_bool(),
        Some(true),
        "{after}"
    );
    assert_eq!(ma_entries(&m), 1);
    // A third run changes nothing.
    install(home.path(), &mut m).unwrap();
    assert_eq!(config(home.path()), after);
}

#[test]
fn multi_agent_v2_set_by_the_user_is_left_alone() {
    for (value, status) in [("true", "on (yours)"), ("false", "off (yours)")] {
        let home = Temp::new();
        std::fs::create_dir_all(home.path().join(".codex")).unwrap();
        let line = format!("[features]\nmulti_agent_v2 = {value}   # my choice\n");
        std::fs::write(home.path().join(".codex/config.toml"), &line).unwrap();
        let mut m = Manifest::default();
        install(home.path(), &mut m).unwrap();
        assert!(config(home.path()).contains(&line), "{value}");
        assert_eq!(ma_entries(&m), 0, "nothing recorded for {value}");
        assert_eq!(multi_agent_status(home.path(), &m), status);
        // A second run still records nothing.
        let (_, entries, _) = plan_install(home.path(), Path::new(AXL), &m, false).unwrap();
        assert!(entries.iter().all(|e| e.key != MA_KEY));
        let plan = plan_uninstall(home.path(), &m).unwrap();
        apply(&plan, datetime!(2026-11-27 12:10:00 UTC)).unwrap();
        assert!(
            config(home.path()).contains(&line),
            "{value} kept on uninstall"
        );
    }
}

#[test]
fn multi_agent_v2_status_without_config() {
    let home = Temp::new();
    assert_eq!(
        multi_agent_status(home.path(), &Manifest::default()),
        "not set"
    );
}

// ---- Delegation hooks (multi_agent_v2 subagents), behind the Codex version gate.

fn install_delegations(home: &Path, manifest: &mut Manifest) -> (Plan, Vec<String>) {
    let (plan, entries, adopted) = plan_install(home, Path::new(AXL), manifest, true).unwrap();
    apply(&plan, datetime!(2026-11-27 12:00:00 UTC)).unwrap();
    for e in entries {
        manifest.record(e);
    }
    (plan, adopted)
}

#[test]
fn delegation_hooks_written_and_removed() {
    let home = home_for("unrelated");
    let mut m = Manifest::default();
    install_delegations(home.path(), &mut m);
    let v = parsed(&config(home.path()));
    for (event, arg, matcher) in [
        ("PreToolUse", "pre-tool-use", Some("spawn_agent")),
        ("SubagentStart", "subagent-start", None),
        ("SubagentStop", "subagent-stop", None),
    ] {
        let groups = v["hooks"][event].as_array().unwrap();
        assert_eq!(groups.len(), 1, "{event}");
        assert_eq!(groups[0].get("matcher").and_then(|m| m.as_str()), matcher);
        let h = &groups[0]["hooks"].as_array().unwrap()[0];
        assert_eq!(
            h["command"].as_str().unwrap(),
            format!("{AXL} hook {arg} --harness codex")
        );
        assert_eq!(h["timeout"].as_integer(), Some(10), "{event}");
    }
    assert_eq!(v["hooks"].as_table().unwrap().len(), 7);

    // Idempotent.
    let (plan, _, adopted) = plan_install(home.path(), Path::new(AXL), &m, true).unwrap();
    assert_eq!(render_diff(&plan), "");
    assert!(adopted.is_empty());

    // A Codex that no longer qualifies: the plan drops them again.
    let (plan, entries, _) = plan_install(home.path(), Path::new(AXL), &m, false).unwrap();
    apply(&plan, datetime!(2026-11-27 12:02:00 UTC)).unwrap();
    for e in entries {
        m.record(e);
    }
    let v = parsed(&config(home.path()));
    assert_eq!(v["hooks"].as_table().unwrap().len(), 4);
    install_delegations(home.path(), &mut m);

    // Uninstall restores the original byte for byte.
    let plan = plan_uninstall(home.path(), &m).unwrap();
    apply(&plan, datetime!(2026-11-27 12:10:00 UTC)).unwrap();
    assert_eq!(tree(home.path()), tree(&fixture("unrelated")));
}

#[test]
fn handmade_delegation_hooks_are_adopted() {
    let home = Temp::new();
    std::fs::create_dir_all(home.path().join(".codex")).unwrap();
    std::fs::write(
        home.path().join(".codex/config.toml"),
        "model = \"o3\"\n\n[[hooks.SubagentStart]]\n[[hooks.SubagentStart.hooks]]\ntype = \"command\"\ncommand = \"/old/axl hook subagent-start\"\n\n[[hooks.PreToolUse]]\nmatcher = \"Bash\"\n[[hooks.PreToolUse.hooks]]\ntype = \"command\"\ncommand = \"my-guard\"\n",
    )
    .unwrap();
    let mut m = Manifest::default();
    let (_, adopted) = install_delegations(home.path(), &mut m);
    assert!(
        adopted
            .iter()
            .any(|a| a.starts_with("hooks.SubagentStart (/old/axl hook")),
        "{adopted:?}"
    );
    let v = parsed(&config(home.path()));
    let starts = v["hooks"]["SubagentStart"].as_array().unwrap();
    assert_eq!(starts.len(), 1);
    assert_eq!(
        starts[0]["hooks"][0]["command"].as_str().unwrap(),
        format!("{AXL} hook subagent-start --harness codex")
    );
    // The user's own PreToolUse guard stays beside Axle's spawn_agent group.
    let pre = v["hooks"]["PreToolUse"].as_array().unwrap();
    assert_eq!(pre.len(), 2, "{pre:?}");
    assert!(
        pre.iter()
            .any(|g| g["hooks"][0]["command"].as_str() == Some("my-guard"))
    );
}

#[test]
fn delegation_hooks_need_a_new_enough_codex() {
    let dir = Temp::new();
    let bin = dir.path().join("bin");
    let path = bin.to_str().unwrap().to_string();
    // No codex on the PATH.
    std::fs::create_dir_all(&bin).unwrap();
    assert!(!delegation_hooks(Some(&path)));
    assert!(!delegation_hooks(None));
    for (version, want) in [
        ("codex-cli 0.146.9", false),
        ("codex-cli 0.147.0", true),
        ("codex-cli 0.174.1", true),
        ("not a version", false),
    ] {
        let _ = std::fs::remove_file(bin.join("codex"));
        common::fake_bin::fake_bin(&bin, "codex", &format!("#!/bin/sh\necho '{version}'\n"));
        assert_eq!(delegation_hooks(Some(&path)), want, "{version}");
    }
}

#[test]
fn handwritten_harness_flag_hook_adopted_without_duplicate() {
    let home = Temp::new();
    std::fs::create_dir_all(home.path().join(".codex")).unwrap();
    std::fs::write(
        home.path().join(".codex/config.toml"),
        "[[hooks.Stop]]\n\n[[hooks.Stop.hooks]]\ntype = \"command\"\ncommand = '\"/x/axl\" hook stop --harness codex'\n",
    )
    .unwrap();
    let mut m = Manifest::default();
    let (_, adopted) = install(home.path(), &mut m).unwrap();
    assert!(
        adopted.iter().any(|a| a.contains("hooks.Stop")),
        "{adopted:?}"
    );
    let after = config(home.path());
    assert!(!after.contains("/x/axl"), "{after}");
    assert_eq!(
        after.matches("hook stop --harness codex").count(),
        1,
        "{after}"
    );
    let hook = m
        .entries
        .iter()
        .find(|e| e.key == "hooks.Stop")
        .and_then(|e| e.original.clone())
        .unwrap();
    assert_eq!(hook[0]["command"], "\"/x/axl\" hook stop --harness codex");

    // A second install leaves one Stop handler.
    install(home.path(), &mut m).unwrap();
    let again = config(home.path());
    assert_eq!(
        again.matches("hook stop --harness codex").count(),
        1,
        "{again}"
    );
    assert_eq!(again, after);
}

#[test]
fn codex_launcher_profile_is_backed_up_recorded_and_restored() {
    let home = Temp::new();
    let manifest_dir = AxlDir::new(home.path());
    let mut manifest = Manifest::default();
    let (initial, _) = plan_launcher(home.path(), Path::new(AXL), &manifest).unwrap();
    assert_eq!(initial.edits.len(), 1);
    let profile = initial.edits[0].path.clone();
    // Another axle block in the profile is neither replaced nor removed.
    let original = "# my shell setup\n# >>> axle >>>\nexport KEEP=1\n# <<< axle <<<\n";
    std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
    std::fs::write(&profile, original).unwrap();
    // Re-plan with the file present, as install does when it encounters an existing profile.
    let (plan, entries) = plan_launcher(home.path(), Path::new(AXL), &manifest).unwrap();
    assert!(entries.iter().any(|e| e.key == "codex-launcher"));
    let profile = &plan.edits[0].path;
    apply(&plan, datetime!(2026-12-13 10:11:12 UTC)).unwrap();
    let changed = std::fs::read_to_string(profile).unwrap();
    assert!(changed.contains("axl codex"), "{changed}");
    assert!(changed.starts_with(original), "{changed}");
    assert!(
        changed.contains("# >>> axle codex launcher >>>"),
        "{changed}"
    );
    let backup = profile.with_file_name(format!(
        "{}.axl-backup-20261213T101112Z",
        profile.file_name().unwrap().to_string_lossy()
    ));
    assert_eq!(std::fs::read_to_string(backup).unwrap(), original);
    for entry in entries {
        manifest.record(entry);
    }
    manifest.save(&manifest_dir).unwrap();
    let uninstall = plan_uninstall(home.path(), &manifest).unwrap();
    apply(&uninstall, datetime!(2026-12-13 10:11:13 UTC)).unwrap();
    assert_eq!(std::fs::read_to_string(profile).unwrap(), original);
}
