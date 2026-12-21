//! `axl config validate`: ask the connected server to validate a local config file.

use std::path::PathBuf;

use crate::client::{Api, AxlDir, read_token_for, target_for};

/// Validate a local workspace or project config file.
pub async fn validate(path: Option<PathBuf>) -> Result<(), String> {
    let path = path.unwrap_or_else(|| PathBuf::from("axle.toml"));
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let file = if path.file_name().is_some_and(|n| n == "config.toml") {
        "repo"
    } else {
        "workspace"
    };
    let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
    let dir = AxlDir::new(std::path::Path::new(&home));
    let target = target_for(&dir, None).map_err(|e| e.to_string())?;
    let token = read_token_for(
        std::env::var("AXL_TOKEN").ok().as_deref(),
        &dir,
        &target.server,
    )
    .map_err(|e| format!("{e}; run `axl login`"))?;
    let body = Api::new(&target.url)
        .scoped(target.scope.as_deref())
        .config_validate(&token, file, &text)
        .await
        .map_err(|e| e.to_string())?;
    if body.get("valid").and_then(serde_json::Value::as_bool) == Some(true) {
        println!("{} is valid", path.display());
        Ok(())
    } else {
        let errors = body
            .get("errors")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .collect::<Vec<_>>();
        Err(format!(
            "{} is invalid:\n- {}",
            path.display(),
            errors.join("\n- ")
        ))
    }
}
