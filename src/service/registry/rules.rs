//! The declarative rules a project's `registry` engine rule evaluates
//! (`delivery::engine::decide::registry_rule`): its approved registry `rule` entries, live or
//! shadow as their approval says, and the `local.*` rules of its applied `.axle/config.toml`
//! that the file's `[extensions] enable` names, always in shadow.

use serde_json::{Value, json};

use super::packs::approved;
use crate::domain::ProjectId;
use crate::settings::ConfigFile;
use crate::store::{Store, StoreResult};

/// The rules, as `RuleContext::extensions["axle.registry"]` holds them.
pub async fn project_rules(store: &dyn Store, project: ProjectId) -> StoreResult<Value> {
    // A folded project's approvals and file are its survivor's.
    let project = store.get_project(project).await?.map_or(project, |p| p.id);
    let mut rules: Vec<Value> = approved(store, project, "rule")
        .await?
        .into_iter()
        .map(|(e, a)| {
            json!({
                "name": e.name,
                "registry": a.registry_id,
                "version": e.version,
                "checksum": e.checksum,
                "live": a.mode == "live",
                // What the owner approved, not what the entry asks for now.
                "permissions": a.permissions,
                "when": e.fields.get("when"),
                "action": e.fields.get("action"),
            })
        })
        .collect();
    let file = store.live_config_snapshots().await?.into_iter().find(|s| {
        s.state == crate::service::config_files::APPLIED
            && s.project_id == Some(project.as_uuid())
            && s.path == ConfigFile::Repo.path()
    });
    if let Some(parsed) = file.and_then(|s| s.parsed_json) {
        let enabled = |name: &str| {
            parsed["extensions"]["enable"]
                .as_array()
                .is_some_and(|a| a.iter().any(|n| n.as_str() == Some(name)))
        };
        for r in parsed["local_rules"].as_array().into_iter().flatten() {
            let Some(name) = r["name"].as_str().filter(|n| enabled(n)) else {
                continue;
            };
            rules.push(json!({
                "name": name,
                "registry": "local",
                "version": "local",
                "checksum": r["checksum"],
                // A repo file is written in pull requests: its rules never act.
                "live": false,
                "permissions": r["permissions"],
                "when": r["when"],
                "action": r["action"],
            }));
        }
    }
    Ok(Value::Array(rules))
}
