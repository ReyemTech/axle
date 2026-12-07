//! OpenHands: axl writes a plugin under the persistence folder; the HTTP fallback in
//! `settings.json` is only checked, never written.

use std::path::{Path, PathBuf};

use axle::install::{EditError, openhands as installer};
use serde_json::{Value, json};

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("axl-openhands-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(root.join(".openhands")).unwrap();
        Self(root)
    }

    fn file(&self) -> PathBuf {
        self.0.join(".openhands/settings.json")
    }

    fn write(&self, v: &Value) -> String {
        let text = serde_json::to_string_pretty(v).unwrap();
        std::fs::write(self.file(), &text).unwrap();
        text
    }

    fn entries(&self) -> Vec<String> {
        std::fs::read_dir(self.0.join(".openhands"))
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .collect()
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn ep() -> installer::Endpoint {
    installer::Endpoint {
        url: "http://127.0.0.1:7420".into(),
        host: Some("mac".into()),
        scope: Some("default".into()),
        token_path: PathBuf::from("/home/u/.axl/token"),
    }
}

/// `ep()` without a scope: no `X-Axl-Scope` is needed.
fn unscoped() -> installer::Endpoint {
    installer::Endpoint {
        scope: None,
        ..ep()
    }
}

fn settings(axle: Value) -> Value {
    json!({
        "schema_version": 7,
        "agent_settings": {"llm": {"model": "x"}, "mcp_config": {
            "docs": {"command": "docs-mcp"},
            "axle": axle,
        }},
    })
}

/// The manual step's reason and snippet; panics on anything else.
fn manual(file: &Path) -> (String, String) {
    match installer::http_check_at(file, &ep()) {
        Err(EditError::NeedsManual {
            file: f,
            reason,
            snippet,
        }) => {
            assert_eq!(f, file);
            (reason, snippet)
        }
        other => panic!("expected a manual step, got {other:?}"),
    }
}

#[test]
fn missing_entry_is_a_manual_step_and_nothing_is_written() {
    let home = Temp::new();
    // No file at all.
    let (reason, snippet) = manual(&home.file());
    assert!(reason.starts_with("no `axle` MCP server yet"), "{reason}");
    assert!(reason.contains("owns settings.json"), "{reason}");
    assert!(home.entries().is_empty(), "{:?}", home.entries());

    // A file with other servers only.
    let text = home.write(
        &json!({"schema_version": 7, "agent_settings": {"mcp_config": {
        "docs": {"command": "docs-mcp"}}}}),
    );
    let (reason, snippet2) = manual(&home.file());
    assert!(reason.starts_with("no `axle` MCP server yet"), "{reason}");
    assert_eq!(snippet, snippet2);
    assert_eq!(std::fs::read_to_string(home.file()).unwrap(), text);
    assert_eq!(home.entries(), vec!["settings.json".to_string()]);

    // The snippet is valid JSON for the SDK's mcp_config, then the Canvas steps.
    let (json_part, rest) = snippet.split_once("\n\n").unwrap();
    let v: Value = serde_json::from_str(json_part).unwrap();
    assert_eq!(
        v,
        json!({"mcpServers": {"axle": {
            "transport": "streamable-http",
            "url": "http://127.0.0.1:7420/mcp",
            "headers": {
                "Authorization": "Bearer ${AXL_TOKEN}",
                "X-Axl-Harness": "openhands",
                "X-Axl-Host": "mac",
                "X-Axl-Scope": "default",
            },
        }}})
    );
    for want in [
        "type SHTTP, URL http://127.0.0.1:7420/mcp, auth Header",
        "  Authorization=Bearer ${AXL_TOKEN}\n",
        "  X-Axl-Harness=openhands\n",
        "(the contents of /home/u/.axl/token) as the OpenHands secret AXL_TOKEN",
        "use http://host.docker.internal:7420/mcp instead",
        "--add-host host.docker.internal:host-gateway",
    ] {
        assert!(rest.contains(want), "missing {want}: {rest}");
    }
}

#[test]
fn a_hand_made_entry_is_configured_and_pull_only() {
    let home = Temp::new();
    // As the Canvas saves it: Header auth, values encrypted.
    let text = home.write(&settings(json!({
        "transport": "http",
        "url": "http://127.0.0.1:7420/mcp/",
        "auth": {"strategy": "header", "headers": {
            "Authorization": "gAAAAABfake",
            "X-Axl-Harness": "gAAAAABfake",
        }},
    })));
    let plan = installer::http_check_at(&home.file(), &unscoped()).unwrap();
    assert!(plan.edits.is_empty() && plan.links.is_empty());
    assert_eq!(plan.notes, vec![installer::HTTP_PULL_ONLY_NOTE.to_string()]);

    // The snippet's own shape, plain, through the Docker host name.
    home.write(&settings(json!({
        "url": "http://host.docker.internal:7420/mcp",
        "headers": {"authorization": "Bearer ${AXL_TOKEN}", "x-axl-harness": "openhands"},
    })));
    installer::http_check_at(&home.file(), &unscoped()).unwrap();

    // A Bearer auth counts as the Authorization header; the legacy mcpServers wrapper too.
    home.write(
        &json!({"agent_settings": {"mcp_config": {"mcpServers": {"axle": {
            "url": "http://127.0.0.1:7420/mcp",
            "auth": {"strategy": "bearer", "value": "gAAAAABfake"},
            "headers": {"X-Axl-Harness": "openhands"},
        }}}}}),
    );
    installer::http_check_at(&home.file(), &unscoped()).unwrap();

    // Checking never writes.
    std::fs::write(home.file(), &text).unwrap();
    installer::http_check_at(&home.file(), &unscoped()).unwrap();
    assert_eq!(std::fs::read_to_string(home.file()).unwrap(), text);
    assert_eq!(home.entries(), vec!["settings.json".to_string()]);
}

#[test]
fn a_scoped_machine_needs_the_scope_header() {
    let home = Temp::new();
    let entry =
        |headers: Value| settings(json!({"url": "http://127.0.0.1:7420/mcp", "headers": headers}));

    // Missing: a token granted several scopes would be refused.
    home.write(&entry(
        json!({"Authorization": "x", "X-Axl-Harness": "openhands"}),
    ));
    let (reason, snippet) = manual(&home.file());
    assert!(
        reason.starts_with(
            "the `axle` MCP server sends no X-Axl-Scope header (this machine uses scope `default`)"
        ),
        "{reason}"
    );
    assert!(
        snippet.contains("\"X-Axl-Scope\": \"default\""),
        "{snippet}"
    );
    assert!(snippet.contains("  X-Axl-Scope=default\n"), "{snippet}");

    // Another scope, in plain text.
    home.write(&entry(json!({
        "Authorization": "x", "X-Axl-Harness": "openhands", "x-axl-scope": "work",
    })));
    let (reason, _) = manual(&home.file());
    assert!(
        reason.starts_with("the `axle` MCP server sends X-Axl-Scope `work`, not `default`"),
        "{reason}"
    );

    // The right scope.
    home.write(&entry(json!({
        "Authorization": "x", "X-Axl-Harness": "openhands", "X-Axl-Scope": "default",
    })));
    let plan = installer::http_check_at(&home.file(), &ep()).unwrap();
    assert_eq!(plan.notes, vec![installer::HTTP_PULL_ONLY_NOTE.to_string()]);

    // Encrypted by the Canvas: accepted, with a note that it could not be checked.
    home.write(&settings(json!({
        "url": "http://127.0.0.1:7420/mcp",
        "auth": {"strategy": "header", "headers": {
            "Authorization": "gAAAAABfake",
            "X-Axl-Harness": "gAAAAABfake",
            "X-Axl-Scope": "gAAAAABfake",
        }},
    })));
    let plan = installer::http_check_at(&home.file(), &ep()).unwrap();
    assert_eq!(plan.notes.len(), 2, "{:?}", plan.notes);
    assert!(
        plan.notes[1].contains("cannot check that it names scope `default`"),
        "{:?}",
        plan.notes
    );
}

#[test]
fn a_wrong_entry_says_what_is_wrong() {
    let home = Temp::new();
    let ok_headers = json!({"Authorization": "Bearer ${AXL_TOKEN}", "X-Axl-Harness": "openhands"});
    let cases = [
        (
            json!({"url": "http://127.0.0.1:9999/mcp", "headers": ok_headers}),
            "points at http://127.0.0.1:9999/mcp, not http://127.0.0.1:7420/mcp",
        ),
        (
            json!({"command": "axl"}),
            "points at no URL, not http://127.0.0.1:7420/mcp",
        ),
        (
            json!({"url": "http://127.0.0.1:7420/mcp", "headers": ok_headers, "enabled": false}),
            "is switched off",
        ),
        (
            json!({"url": "http://127.0.0.1:7420/mcp", "headers": {"X-Axl-Harness": "openhands"}}),
            "sends no Authorization header",
        ),
        (
            json!({"url": "http://127.0.0.1:7420/mcp", "headers": {"Authorization": "x"}}),
            "sends no X-Axl-Harness header",
        ),
        (
            json!({"url": "http://127.0.0.1:7420/mcp",
                   "headers": {"Authorization": "x", "X-Axl-Harness": "codex"}}),
            "sends X-Axl-Harness `codex`, not `openhands`",
        ),
    ];
    for (axle, want) in cases {
        home.write(&settings(axle));
        let (reason, _) = manual(&home.file());
        assert!(reason.contains(want), "{want}: {reason}");
    }

    std::fs::write(home.file(), "{ not json").unwrap();
    let (reason, _) = manual(&home.file());
    assert!(reason.starts_with("the file is not valid JSON"), "{reason}");
    // The unreadable file is not quoted back.
    assert!(!reason.contains("not json"), "{reason}");
}

#[test]
fn http_entry_presence_is_read_only() {
    let home = Temp::new();
    let dir = home.0.join(".openhands");
    assert!(!installer::http_entry_present_in(&dir));
    home.write(&json!({"agent_settings": {"mcp_config": {}}}));
    assert!(!installer::http_entry_present_in(&dir));
    let text = home.write(&settings(json!({"url": "http://127.0.0.1:7420/mcp"})));
    assert!(installer::http_entry_present_in(&dir));
    assert_eq!(std::fs::read_to_string(home.file()).unwrap(), text);
}

#[test]
fn persistence_dir_honours_oh_persistence_dir() {
    let home = Path::new("/home/u");
    assert_eq!(
        installer::persistence_dir(home, Some("/data/oh")),
        Path::new("/data/oh")
    );
    assert_eq!(
        installer::persistence_dir(home, None),
        Path::new("/home/u/.openhands")
    );
}

#[test]
fn endpoint_comes_from_the_machine_config() {
    let home = Temp::new();
    std::fs::create_dir_all(home.0.join(".axl")).unwrap();
    std::fs::write(
        home.0.join(".axl/config.toml"),
        "server_url = \"https://axle.example.com/\"\nhost = \"studio\"\n",
    )
    .unwrap();
    let ep = installer::Endpoint::for_home(&home.0);
    assert_eq!(ep.url, "https://axle.example.com");
    assert_eq!(ep.mcp_url(), "https://axle.example.com/mcp");
    assert_eq!(ep.host.as_deref(), Some("studio"));
    assert_eq!(ep.token_path, home.0.join(".axl/token"));
    assert_eq!(ep.docker_mcp_url(), None);
}

// ---- The plugin ----

use axle::install::{EntryKind, Harness, Manifest, apply};

fn now() -> time::OffsetDateTime {
    time::macros::datetime!(2026-12-06 10:00:00 UTC)
}

/// Every file of a freshly planned plugin parses, and has the shape OpenHands' loader reads.
fn assert_plugin_shape(plugin: &Path, axl: &str) {
    let json = |rel: &str| -> Value {
        serde_json::from_str(&std::fs::read_to_string(plugin.join(rel)).unwrap()).unwrap()
    };
    let manifest = json(".plugin/plugin.json");
    assert_eq!(manifest["name"], "axle");
    assert_eq!(manifest["version"], axle::version::VERSION);
    let mcp = json(".mcp.json");
    assert_eq!(mcp["mcpServers"]["axle"]["command"], axl);
    assert_eq!(
        mcp["mcpServers"]["axle"]["args"],
        json!(["bridge", "--harness", "openhands"])
    );
    let hooks = json("hooks/hooks.json");
    let events: Vec<&String> = hooks.as_object().unwrap().keys().collect();
    assert_eq!(events.len(), 3, "{hooks}");
    for (event, arg) in [
        ("SessionStart", "session-start"),
        ("UserPromptSubmit", "user-prompt-submit"),
        ("Stop", "stop"),
    ] {
        let group = &hooks[event][0];
        assert_eq!(group["matcher"], "*");
        let hook = &group["hooks"][0];
        assert_eq!(hook["type"], "command");
        let cmd = hook["command"].as_str().unwrap();
        assert!(
            cmd.ends_with(&format!(" hook {arg} --harness openhands")),
            "{cmd}"
        );
        assert!(axle::install::is_axl_hook_command(cmd).is_some(), "{cmd}");
        assert!(hook["timeout"].as_u64().unwrap() > 0);
    }
    let skill = std::fs::read_to_string(plugin.join("skills/axle/SKILL.md")).unwrap();
    assert!(
        skill.starts_with("---\nname: axle\ndescription: "),
        "{skill}"
    );
    assert!(skill.contains(axle::install::INSTRUCTIONS.trim()));
}

#[test]
fn plugin_round_trip_in_a_custom_persistence_dir() {
    let home = Temp::new();
    // As `$OH_PERSISTENCE_DIR` names it.
    let dir = home.0.join("oh-data");
    assert_eq!(
        installer::persistence_dir(&home.0, dir.to_str()),
        dir.as_path()
    );
    let axl = "/opt/axl tools/axl";
    let mut manifest = Manifest::default();
    let (plan, entries, adopted) =
        installer::plan_install_in(&dir, Path::new(axl), &manifest).unwrap();
    assert!(adopted.is_empty() && plan.notes.is_empty());
    apply(&plan, now()).unwrap();
    let plugin = dir.join("plugins/axle");
    assert_plugin_shape(&plugin, axl);
    // The quoted path survives the shell OpenHands runs the hook through.
    let hooks = std::fs::read_to_string(plugin.join("hooks/hooks.json")).unwrap();
    assert!(hooks.contains("'/opt/axl tools/axl' hook stop"), "{hooks}");
    assert_eq!(entries.len(), 5);
    for e in entries {
        assert_eq!(e.harness, Harness::Openhands);
        assert_eq!(e.kind, EntryKind::CreatedFile);
        assert!(e.file.starts_with(&plugin));
        manifest.record(e);
    }
    assert!(installer::plugin_installed(&home.0, dir.to_str()));
    assert!(!installer::plugin_installed(&home.0, None));
    assert_eq!(installer::recorded_dirs(&manifest), vec![dir.clone()]);

    // Refresh: nothing to change.
    let (again, _, _) = installer::plan_install_in(&dir, Path::new(axl), &manifest).unwrap();
    assert!(again.edits.iter().all(|e| e.before == e.after));

    // Another axl: rewritten without a backup, since the files were axl's own.
    let other = "/usr/local/bin/axl";
    let (moved, _, _) = installer::plan_install_in(&dir, Path::new(other), &manifest).unwrap();
    apply(&moved, now()).unwrap();
    assert_plugin_shape(&plugin, other);
    let leftovers: Vec<_> = walk(&dir)
        .into_iter()
        .filter(|p| p.contains("axl-backup"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    // The HTTP fallback entry beside the plugin is named.
    std::fs::write(
        dir.join("settings.json"),
        settings(json!({"url": "http://127.0.0.1:7420/mcp"})).to_string(),
    )
    .unwrap();
    let (noted, _, _) = installer::plan_install_in(&dir, Path::new(other), &manifest).unwrap();
    assert_eq!(noted.notes, vec![installer::HTTP_ALSO_NOTE.to_string()]);

    // Uninstall: an unchanged plan deletes the four files, backing up nothing.
    let plan = installer::plan_uninstall(&home.0, &manifest).unwrap();
    assert_eq!(plan.edits.len(), 5);
    assert!(
        plan.edits
            .last()
            .unwrap()
            .path
            .ends_with(installer::WRITTEN_FILE)
    );
    assert!(plan.edits.iter().all(|e| e.after.is_none()));
    assert!(plan.notes.is_empty(), "{:?}", plan.notes);
    // A changed file is copied outside `plugins/` before it goes.
    std::fs::write(plugin.join(".mcp.json"), "{\"mcpServers\": {}}").unwrap();
    let plan = installer::plan_uninstall(&home.0, &manifest).unwrap();
    assert_eq!(plan.notes.len(), 1, "{:?}", plan.notes);
    apply(&plan, now()).unwrap();
    for f in installer::PLUGIN_FILES {
        assert!(!plugin.join(f).exists(), "{f}");
    }
    let kept = dir.join("axle-plugin.axl-backup-20261206T100000Z/.mcp.json");
    assert_eq!(
        std::fs::read_to_string(kept).unwrap(),
        "{\"mcpServers\": {}}"
    );
    // Only the changed file was kept, and nothing inside the plugin folder.
    assert_eq!(
        walk(&dir.join("axle-plugin.axl-backup-20261206T100000Z")),
        vec![".mcp.json".to_string()]
    );
    assert!(
        walk(&plugin).iter().all(|p| !p.contains("axl-backup")),
        "{:?}",
        walk(&plugin)
    );
}

#[test]
fn a_users_own_file_in_the_plugin_folder_is_backed_up_outside_it() {
    let home = Temp::new();
    let dir = home.0.join(".openhands");
    let plugin = dir.join("plugins/axle");
    std::fs::create_dir_all(plugin.join(".plugin")).unwrap();
    std::fs::write(plugin.join(".plugin/plugin.json"), "{\"name\": \"mine\"}").unwrap();
    let (plan, _, _) =
        installer::plan_install_in(&dir, Path::new("/bin/axl"), &Manifest::default()).unwrap();
    apply(&plan, now()).unwrap();
    assert_plugin_shape(&plugin, "/bin/axl");
    assert_eq!(
        std::fs::read_to_string(
            dir.join("axle-plugin.axl-backup-20261206T100000Z/.plugin/plugin.json")
        )
        .unwrap(),
        "{\"name\": \"mine\"}"
    );
}

/// Every file under `root`, relative.
fn walk(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p.strip_prefix(root).unwrap().display().to_string());
            }
        }
    }
    out
}

#[test]
fn detected_by_folder_or_agent_canvas_and_delivered_by_hooks() {
    use std::os::unix::fs::PermissionsExt;
    let home = Temp::new();
    let h = Harness::Openhands;
    // `Temp::new` makes `.openhands`.
    assert!(h.detect_with(&home.0, None, None));
    std::fs::remove_dir_all(home.0.join(".openhands")).unwrap();
    assert!(!h.detect_with(&home.0, None, None));
    // Not run, only looked up on PATH.
    let bin = home.0.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("agent-canvas"), "").unwrap();
    std::fs::set_permissions(
        bin.join("agent-canvas"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    assert!(h.detect_with(&home.0, Some(bin.as_os_str()), None));
    assert!(!h.pull_only());
    assert!(h.never_woken());
}

/// A user's own `axl` wrapper in `.mcp.json` is the user's change, even though it looks like
/// what axl would write for that path: refresh and uninstall back it up.
#[test]
fn a_user_edited_command_is_backed_up_on_refresh_and_uninstall() {
    let home = Temp::new();
    let dir = home.0.join(".openhands");
    let plugin = dir.join("plugins/axle");
    let axl = Path::new("/usr/local/bin/axl");
    let mut manifest = Manifest::default();
    let (plan, entries, _) = installer::plan_install_in(&dir, axl, &manifest).unwrap();
    apply(&plan, now()).unwrap();
    for e in entries {
        manifest.record(e);
    }
    let mcp = plugin.join(".mcp.json");
    let wrapped = std::fs::read_to_string(&mcp)
        .unwrap()
        .replace("/usr/local/bin/axl", "/home/u/bin/axl-wrapper");
    std::fs::write(&mcp, &wrapped).unwrap();

    // Refresh: the wrapper is replaced, and kept outside the plugin folder first.
    let (plan, _, _) = installer::plan_install_in(&dir, axl, &manifest).unwrap();
    apply(&plan, now()).unwrap();
    let backup = dir.join("axle-plugin.axl-backup-20261206T100000Z");
    assert_eq!(walk(&backup), vec![".mcp.json".to_string()]);
    assert_eq!(
        std::fs::read_to_string(backup.join(".mcp.json")).unwrap(),
        wrapped
    );
    assert_plugin_shape(&plugin, "/usr/local/bin/axl");

    // Uninstall after the same edit: kept again; the untouched files are not.
    std::fs::remove_dir_all(&backup).unwrap();
    std::fs::write(&mcp, &wrapped).unwrap();
    let plan = installer::plan_uninstall(&home.0, &manifest).unwrap();
    assert_eq!(plan.notes.len(), 1, "{:?}", plan.notes);
    apply(&plan, now()).unwrap();
    assert_eq!(walk(&backup), vec![".mcp.json".to_string()]);
    assert_eq!(
        std::fs::read_to_string(backup.join(".mcp.json")).unwrap(),
        wrapped
    );
    assert!(walk(&plugin).is_empty(), "{:?}", walk(&plugin));
}
