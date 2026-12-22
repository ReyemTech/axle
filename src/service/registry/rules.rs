//! The declarative rules a project's `registry` engine rule evaluates
//! (`delivery::engine::decide::registry_rule`): its approved registry `rule` entries, live or
//! shadow as their approval says, and the `local.*` rules of its applied `.axle/config.toml`
//! that the file's `[extensions] enable` names: in shadow unless the owner approved them
//! into `[extensions] live` ([`local_live`]).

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
    if let Some(parsed) = repo_file(store, project).await? {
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
                "live": local_live(&parsed, r),
                "permissions": r["permissions"],
                "when": r["when"],
                "action": r["action"],
            }));
        }
    }
    Ok(Value::Array(rules))
}

/// The project's applied `.axle/config.toml`, as stored (`parsed_json`).
pub async fn repo_file(store: &dyn Store, project: ProjectId) -> StoreResult<Option<Value>> {
    let file = store.live_config_snapshots().await?.into_iter().find(|s| {
        s.state == crate::service::config_files::APPLIED
            && s.project_id == Some(project.as_uuid())
            && s.path == ConfigFile::Repo.path()
    });
    Ok(file.and_then(|s| s.parsed_json))
}

/// Whether local rule `r` of the applied file `parsed` acts: the owner approved its name
/// into `[extensions] live` at this checksum (`extensions.live_rules`). A repo file is
/// written in pull requests, so the file alone never makes a rule live.
pub fn local_live(parsed: &Value, r: &Value) -> bool {
    let name = r["name"].as_str().unwrap_or_default();
    parsed["extensions"]["live_rules"][name] == r["checksum"] && !r["checksum"].is_null()
}
