//! Hermes `pre_llm_call` identity lookup.
//!
//! Hermes starts MCP servers before it has selected a conversation, so the hook is the
//! only trusted per-turn identity source. Its session id is resolved against Hermes'
//! local state database; missing rows and unusable workspaces fail closed.

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::Value;
use sqlx::Connection;

use crate::bridge::session_file::SessionInfo;
use crate::domain::SessionId;

/// Parse the native session id from Hermes' `pre_llm_call` JSON payload.
pub fn parse_session_id(input: &str) -> Option<String> {
    let value: Value = serde_json::from_str(input).ok()?;
    let session = value.get("session_id")?.as_str()?.trim();
    if session.is_empty() || session.len() > 200 || session.chars().any(char::is_control) {
        return None;
    }
    Some(session.to_string())
}

/// Look up a Hermes session's working directory in `state.db`.
///
/// Only an existing absolute directory attached to the exact session id is accepted.
/// Hermes' database is opened read-only and the session id is bound as data.
pub async fn workspace_for_session(db: &Path, session_id: &str) -> Option<PathBuf> {
    if session_id.is_empty() || session_id.len() > 200 {
        return None;
    }
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(db)
        .read_only(true)
        .busy_timeout(std::time::Duration::from_millis(250));
    let mut conn = sqlx::SqliteConnection::connect_with(&options).await.ok()?;
    let cwd: Option<String> = sqlx::query_scalar("SELECT cwd FROM sessions WHERE id = ?")
        .bind(session_id)
        .fetch_optional(&mut conn)
        .await
        .ok()?;
    let cwd = cwd?;
    let path = PathBuf::from(cwd);
    (path.is_absolute() && path.is_dir()).then_some(path)
}

/// Hermes accepts only this field from a shell `pre_llm_call` hook.
pub fn context_output(context: &str) -> Option<String> {
    (!context.trim().is_empty()).then(|| serde_json::json!({"context": context}).to_string())
}

/// Hermes' profile database. `HERMES_HOME` follows the selected profile; otherwise the
/// default profile lives under `~/.hermes`.
pub fn state_db_path(hermes_home: Option<&str>, home: &Path) -> PathBuf {
    hermes_home
        .filter(|p| !p.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".hermes"))
        .join("state.db")
}

/// A private file names the stable Axle session corresponding to one Hermes conversation.
pub fn session_file(home: &Path, hermes_session: &str) -> Option<PathBuf> {
    if hermes_session.is_empty() || hermes_session.len() > 200 {
        return None;
    }
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(hermes_session.as_bytes());
    let key: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    Some(home.join(".axl").join("hermes").join(format!("{key}.json")))
}

/// The persisted inbox cursor sits beside the private stable session identity.
pub fn inbox_cursor_path(session_file: &Path) -> PathBuf {
    session_file.with_extension("cursor")
}

/// Reuse a prior registered identity, or persist the new one before its first register.
/// The file is private and the full Hermes id is checked on read to defend against hash
/// collisions or a replaced file.
pub fn stable_session(
    home: &Path,
    hermes_session: &str,
    mut info: SessionInfo,
) -> Result<(PathBuf, SessionInfo), String> {
    let path = session_file(home, hermes_session).ok_or("invalid Hermes session id")?;
    match std::fs::read(&path) {
        Ok(bytes) => {
            let existing: SessionInfo = serde_json::from_slice(&bytes)
                .map_err(|_| "saved Hermes session identity is unreadable".to_string())?;
            if existing.harness != "hermes"
                || existing.harness_session.as_deref() != Some(hermes_session)
                || existing.server_url != info.server_url
                || existing.server != info.server
                || existing.scope != info.scope
                || existing.project_key != info.project_key
            {
                return Err("saved Hermes session identity no longer matches its workspace".into());
            }
            info.session_id = existing.session_id;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            info.session_id = SessionId::new();
        }
        Err(error) => return Err(format!("cannot read Axle Hermes session: {error}")),
    }

    let dir = path.parent().ok_or("invalid Hermes session path")?;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder
        .create(dir)
        .map_err(|e| format!("cannot create Axle Hermes session directory: {e}"))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("cannot secure Axle Hermes session directory: {e}"))?;
    info.harness = "hermes".into();
    info.harness_session = Some(hermes_session.to_string());
    let bytes = serde_json::to_vec(&info).map_err(|e| format!("cannot encode session: {e}"))?;
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)
        .map_err(|e| format!("cannot write Axle Hermes session: {e}"))?;
    file.write_all(&bytes)
        .map_err(|e| format!("cannot write Axle Hermes session: {e}"))?;
    drop(file);
    std::fs::rename(&temp, &path).map_err(|e| format!("cannot save Axle Hermes session: {e}"))?;
    Ok((path, info))
}

/// Pull unread messages at the beginning of a Hermes turn. Identity comes exclusively from
/// the hook payload and Hermes state database; the shared MCP server receives no session id.
pub async fn run(
    input: &str,
    home: Option<&Path>,
    env: &(dyn Fn(&str) -> Option<String> + Sync),
) -> super::Output {
    let Some(home) = home else {
        return super::Output::default();
    };
    let Some(hermes_session) = parse_session_id(input) else {
        return super::Output::default();
    };
    let db = state_db_path(env("HERMES_HOME").as_deref(), home);
    let Some(workspace) = workspace_for_session(&db, &hermes_session).await else {
        return super::Output::default();
    };

    let names = [
        "HOME",
        "AXL_HOST",
        "AXL_PROJECT",
        "AXL_SERVER_URL",
        "AXL_TOKEN",
    ];
    let bridge_env = crate::bridge::project::Env::from_pairs(
        names
            .into_iter()
            .filter_map(|key| env(key).map(|value| (key, value))),
    );
    let config = crate::bridge::Config::resolve("hermes", &workspace, &bridge_env);
    let mut session_info = config.session_info();
    session_info.workspace = Some(workspace.to_string_lossy().into_owned());
    let (file, info) = match stable_session(home, &hermes_session, session_info) {
        Ok(value) => value,
        Err(error) => {
            return super::Output {
                stdout: None,
                stderr: Some(error),
            };
        }
    };
    let env_token = env("AXL_TOKEN");
    let token = match super::token(home, env_token.as_deref(), &info) {
        Ok(token) => token,
        Err(error) => {
            return super::Output {
                stdout: None,
                stderr: Some(error),
            };
        }
    };
    let http = match super::client(&info) {
        Ok(client) => client,
        Err(error) => {
            return super::Output {
                stdout: None,
                stderr: Some(error),
            };
        }
    };
    if let Err(error) = register(
        &http,
        &info,
        &token,
        config.host,
        config.project_key,
        config.folder,
    )
    .await
    {
        return super::Output {
            stdout: None,
            stderr: Some(error),
        };
    }
    if let Err(error) = heartbeat(&http, &info, &token).await {
        return super::Output {
            stdout: None,
            stderr: Some(error),
        };
    }

    let cursor = inbox_cursor_path(&file);
    let mail = match super::mail_with_cursor(
        super::Event::UserPromptSubmit,
        input,
        &file,
        &info,
        &token,
        &http,
        &cursor,
    )
    .await
    {
        Ok(output) => output,
        Err(error) => {
            return super::Output {
                stdout: None,
                stderr: Some(error),
            };
        }
    };
    let output = super::append_usage_warning(
        mail,
        super::Event::UserPromptSubmit,
        home,
        &info,
        &token,
        &http,
    )
    .await;
    let context = output
        .as_deref()
        .and_then(|mail| serde_json::from_str::<Value>(mail).ok())
        .and_then(|value| {
            value
                .pointer("/hookSpecificOutput/additionalContext")?
                .as_str()
                .map(str::to_string)
        });
    super::Output {
        stdout: context.as_deref().and_then(context_output),
        stderr: None,
    }
}

async fn register(
    http: &reqwest::Client,
    info: &SessionInfo,
    token: &str,
    host: String,
    project_key: Option<String>,
    folder: Option<String>,
) -> Result<(), String> {
    let url = format!("{}/v1/register", info.server_url.trim_end_matches('/'));
    let request = http.post(url).bearer_auth(token).json(&serde_json::json!({
        "session_id": info.session_id,
        "host": host,
        "harness": "hermes",
        "project_key": project_key,
        "folder": folder,
    }));
    let response = super::budget(request.send())
        .await?
        .map_err(|error| format!("axle server unreachable: {}", error.without_url()))?;
    if response.status().is_success() {
        Ok(())
    } else {
        Err(super::refused(response.status()))
    }
}

async fn heartbeat(http: &reqwest::Client, info: &SessionInfo, token: &str) -> Result<(), String> {
    let url = format!("{}/v1/heartbeat", info.server_url.trim_end_matches('/'));
    let request = http
        .post(url)
        .bearer_auth(token)
        .json(&serde_json::json!({"session_id": info.session_id}));
    let response = super::budget(request.send())
        .await?
        .map_err(|error| format!("axle server unreachable: {}", error.without_url()))?;
    if response.status().is_success() {
        Ok(())
    } else {
        Err(super::refused(response.status()))
    }
}
