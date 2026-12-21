//! `axl config validate`: ask the connected server to validate a local config file.

use std::path::{Path, PathBuf};

use crate::bridge::project::{Env, resolve_project};
use crate::client::{Api, AxlDir, read_token_for, target_for};

/// What `validate` reads from the process, passed in so tests can set it.
pub struct ConfigEnv {
    pub vars: Env,
    pub cwd: PathBuf,
    pub home: PathBuf,
    pub host: String,
}

/// Validate a local workspace or project config file.
pub async fn validate(path: Option<PathBuf>, env: &ConfigEnv) -> Result<String, String> {
    let path = path.unwrap_or_else(|| PathBuf::from("axle.toml"));
    let full = env.cwd.join(&path);
    let text = std::fs::read_to_string(&full)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let repo = path.file_name().is_some_and(|n| n == "config.toml");
    // A repo file's schedules name that project's jobs, so the server needs the project.
    let project = if repo {
        // From the folder holding `.axle`, as a session there resolves it (a local key names it).
        let dir = full.parent().unwrap_or(Path::new("."));
        let dir = match dir.file_name() {
            Some(n) if n == ".axle" => dir.parent().unwrap_or(dir),
            _ => dir,
        };
        Some(resolve_project(dir, &env.vars, &env.host).ok_or(
            "cannot tell the project for this file; set AXL_PROJECT or run it inside the repository",
        )?)
    } else {
        None
    };
    let dir = AxlDir::new(&env.home);
    let mut target = target_for(&dir, Some(&env.cwd)).map_err(|e| e.to_string())?;
    if let Some(url) = env
        .vars
        .get("AXL_SERVER_URL")
        .map(str::trim)
        .filter(|u| !u.is_empty())
    {
        target.url = url.trim_end_matches('/').to_string();
    }
    let token = read_token_for(env.vars.get("AXL_TOKEN"), &dir, &target.server)
        .map_err(|e| format!("{e}; run `axl login`"))?;
    let body = Api::new(&target.url)
        .scoped(target.scope.as_deref())
        .config_validate(
            &token,
            if repo { "repo" } else { "workspace" },
            &text,
            project.as_deref(),
        )
        .await
        .map_err(|e| e.to_string())?;
    if body.get("valid").and_then(serde_json::Value::as_bool) == Some(true) {
        Ok(format!("{} is valid", path.display()))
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
