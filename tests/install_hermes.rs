use std::path::{Path, PathBuf};

use axle::install::{Harness, Manifest, apply, hermes};
use time::macros::datetime;

const AXL: &str = "/opt/axl/bin/axl";

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("axl-hermes-install-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn write(&self, rel: &str, contents: &str) {
        let path = self.0.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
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

fn apply_install(home: &Path, manifest: &mut Manifest) {
    let (plan, entries, _) = hermes::plan_install(home, Path::new(AXL), manifest).unwrap();
    apply(&plan, datetime!(2026-12-07 12:00:00 UTC)).unwrap();
    for entry in entries {
        manifest.record(entry);
    }
}

#[test]
fn installs_only_a_pre_llm_call_hook_and_round_trips() {
    let home = Temp::new();
    let mut manifest = Manifest::default();
    apply_install(&home.0, &mut manifest);
    let installed = home.read(".hermes/config.yaml");
    assert!(installed.contains("pre_llm_call:"));
    assert!(installed.contains("axl hook user-prompt-submit --harness hermes"));
    assert!(installed.contains("timeout: 30"));
    assert!(!installed.contains("mcp_servers:"));

    apply_install(&home.0, &mut manifest);
    assert_eq!(home.read(".hermes/config.yaml"), installed);

    let plan = hermes::plan_uninstall(&home.0, &manifest).unwrap();
    apply(&plan, datetime!(2026-12-07 12:30:00 UTC)).unwrap();
    assert!(!home.0.join(".hermes/config.yaml").exists());
}

#[test]
fn uninstall_preserves_hooks_added_after_axle_installs_into_a_new_file() {
    let home = Temp::new();
    let mut manifest = Manifest::default();
    apply_install(&home.0, &mut manifest);
    let mut installed = home.read(".hermes/config.yaml");
    assert!(installed.contains("hooks:\n  pre_llm_call:\n    # >>> axle >>>"));
    installed.push_str("  post_llm_call:\n    - command: echo user-owned\n");
    home.write(".hermes/config.yaml", &installed);

    let plan = hermes::plan_uninstall(&home.0, &manifest).unwrap();
    apply(&plan, datetime!(2026-12-07 12:30:00 UTC)).unwrap();
    let after = home.read(".hermes/config.yaml");
    assert!(!after.contains("axl hook user-prompt-submit"));
    assert!(after.contains("post_llm_call:\n    - command: echo user-owned"));
    assert!(!after.contains("pre_llm_call:"));
}

#[test]
fn uninstall_preserves_later_items_under_existing_pre_llm_call() {
    let home = Temp::new();
    home.write(
        ".hermes/config.yaml",
        "model: gpt-4\nhooks:\n  post_llm_call:\n    - command: echo done\n",
    );
    let mut manifest = Manifest::default();
    apply_install(&home.0, &mut manifest);
    let mut installed = home.read(".hermes/config.yaml");
    installed.push_str("    - command: echo user-added-later\n");
    home.write(".hermes/config.yaml", &installed);

    let plan = hermes::plan_uninstall(&home.0, &manifest).unwrap();
    apply(&plan, datetime!(2026-12-07 12:30:00 UTC)).unwrap();
    let after = home.read(".hermes/config.yaml");
    assert!(after.contains("pre_llm_call:\n    - command: echo user-added-later"));
    assert!(after.contains("post_llm_call:\n    - command: echo done"));
}

#[test]
fn uninstall_keeps_a_preexisting_empty_hooks_mapping() {
    let home = Temp::new();
    home.write(".hermes/config.yaml", "model: gpt-4\nhooks:\n");
    let mut manifest = Manifest::default();
    apply_install(&home.0, &mut manifest);

    let plan = hermes::plan_uninstall(&home.0, &manifest).unwrap();
    apply(&plan, datetime!(2026-12-07 12:30:00 UTC)).unwrap();
    assert_eq!(home.read(".hermes/config.yaml"), "model: gpt-4\nhooks:\n");
}

#[test]
fn refuses_four_space_event_indentation_without_rewriting_valid_config() {
    let home = Temp::new();
    let original = "model: gpt-4\nhooks:\n    post_llm_call:\n        - command: echo done\n";
    home.write(".hermes/config.yaml", original);

    assert!(hermes::plan_install(&home.0, Path::new(AXL), &Manifest::default()).is_err());
    assert_eq!(home.read(".hermes/config.yaml"), original);
}

#[test]
fn preserves_unrelated_hermes_config_and_refuses_to_replace_user_hook() {
    let home = Temp::new();
    let original = "model: gpt-4\nhooks:\n  post_llm_call:\n    - command: echo done\n";
    home.write(".hermes/config.yaml", original);
    let mut manifest = Manifest::default();
    apply_install(&home.0, &mut manifest);
    let installed = home.read(".hermes/config.yaml");
    assert!(installed.starts_with("model: gpt-4\n"));
    assert!(installed.contains("post_llm_call:"));
    assert!(installed.contains("pre_llm_call:"));
    let uninstall = hermes::plan_uninstall(&home.0, &manifest).unwrap();
    apply(&uninstall, datetime!(2026-12-07 12:30:00 UTC)).unwrap();
    assert_eq!(home.read(".hermes/config.yaml"), original);

    let other = Temp::new();
    other.write(
        ".hermes/config.yaml",
        "hooks:\n  pre_llm_call:\n    - command: echo user-owned\n",
    );
    assert!(hermes::plan_install(&other.0, Path::new(AXL), &Manifest::default()).is_err());

    let flow = Temp::new();
    flow.write(".hermes/config.yaml", "hooks: {}\n");
    assert!(hermes::plan_install(&flow.0, Path::new(AXL), &Manifest::default()).is_err());
    assert_eq!(flow.read(".hermes/config.yaml"), "hooks: {}\n");
}

#[test]
fn hermes_is_detected_and_named() {
    let home = Temp::new();
    std::fs::create_dir_all(home.0.join(".hermes")).unwrap();
    assert!(Harness::Hermes.detect(&home.0, None));
    assert_eq!(Harness::Hermes.name(), "hermes");
}

#[test]
fn quotes_axl_binary_paths_with_spaces_for_hermes_command_parsing() {
    let home = Temp::new();
    let (plan, _, _) = hermes::plan_install(
        &home.0,
        Path::new("/opt/Agent Tools/axl"),
        &Manifest::default(),
    )
    .unwrap();
    let after = plan.edits[0].after.as_deref().unwrap();
    assert!(after.contains("''/opt/Agent Tools/axl'' hook user-prompt-submit"));
}
