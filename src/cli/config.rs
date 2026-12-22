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

/// `axl config bind|status|sync`: the scope's workspace config repo, on the server's
/// `/v1/admin/config*` routes. Like `axl registry`, each acts as the owner.
pub enum OwnerCommand {
    Bind {
        repo: String,
        branch: Option<String>,
        trust_merges: bool,
    },
    Status,
    Sync,
}

/// Runs one owner command and prints its answer (the server's JSON with `json_out`).
pub async fn run(
    env: &mut crate::cli::github::GithubEnv<'_>,
    command: OwnerCommand,
    json_out: bool,
    no_browser: bool,
) -> Result<serde_json::Value, crate::client::ClientError> {
    let client = crate::cli::github::OwnerClient::connect(env, no_browser).await?;
    let answer = match &command {
        OwnerCommand::Status => client.get("/v1/admin/config").await?,
        OwnerCommand::Bind {
            repo,
            branch,
            trust_merges,
        } => {
            client
                .post(
                    "/v1/admin/config/bind",
                    &serde_json::json!({ "repo": repo, "branch": branch, "trust_merges": trust_merges }),
                )
                .await?
        }
        OwnerCommand::Sync => {
            client
                .post("/v1/admin/config/sync", &serde_json::json!({}))
                .await?
        }
    };
    let text = if json_out {
        format!(
            "{}\n",
            serde_json::to_string_pretty(&answer).unwrap_or_default()
        )
    } else if matches!(command, OwnerCommand::Sync) {
        render_sync(&answer)
    } else {
        render_status(&answer)
    };
    let _ = env.out.write_all(text.as_bytes());
    Ok(answer)
}

fn short(v: &serde_json::Value) -> String {
    let s = v.as_str().unwrap_or("none");
    s.get(..12).unwrap_or(s).to_string()
}

/// The binding and its sync state, a line each.
pub fn render_status(v: &serde_json::Value) -> String {
    let b = &v["binding"];
    if b.is_null() {
        return "No workspace config repo is bound.\n".to_string();
    }
    let mut out = format!(
        "{} @ {}  trust merges: {}\n",
        b["repo"].as_str().unwrap_or_default(),
        b["branch"].as_str().unwrap_or_default(),
        if b["trust_merges"].as_bool() == Some(true) {
            "yes"
        } else {
            "no"
        },
    );
    out.push_str(&format!(
        "in force: {}  synced: {}  pending push: {}\n",
        short(&v["live_commit"]),
        short(&b["synced_commit"]),
        short(&b["pending_commit"]),
    ));
    if let Some(e) = b["last_error"].as_str() {
        out.push_str(&format!("last sync failed: {e}\n"));
    }
    let n = v["pending_changes"].as_u64().unwrap_or(0);
    if n > 0 {
        out.push_str(&format!("{n} change(s) wait for approval on Needs you\n"));
    }
    out
}

/// One sync's outcome.
pub fn render_sync(v: &serde_json::Value) -> String {
    let mut out = format!(
        "{} at {}",
        v["outcome"].as_str().unwrap_or_default(),
        short(&v["commit"])
    );
    if let Some(n) = v["pending"].as_u64().filter(|n| *n > 0) {
        out.push_str(&format!("; {n} change(s) wait for approval"));
    }
    out.push('\n');
    for e in v["errors"].as_array().into_iter().flatten() {
        out.push_str(&format!("- {}\n", e.as_str().unwrap_or_default()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn renders_status_and_sync() {
        assert_eq!(
            render_status(&json!({"binding": null})),
            "No workspace config repo is bound.\n"
        );
        let text = render_status(&json!({
            "binding": {"repo": "acme/ws", "branch": "main", "trust_merges": false,
                        "synced_commit": "0123456789abcdef", "pending_commit": null,
                        "last_error": "axle.toml: bad"},
            "live_commit": "0123456789abcdef", "pending_changes": 2
        }));
        assert_eq!(
            text,
            "acme/ws @ main  trust merges: no\nin force: 0123456789ab  synced: 0123456789ab  pending push: none\nlast sync failed: axle.toml: bad\n2 change(s) wait for approval on Needs you\n"
        );
        assert_eq!(
            render_sync(
                &json!({"outcome": "refused", "commit": "abc", "pending": 0, "errors": ["x"]})
            ),
            "refused at abc\n- x\n"
        );
    }
}
