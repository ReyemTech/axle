//! Shared authentication and repository identity for `axl check` and its push hook.

use std::path::Path;

use crate::client::{self, AxlDir};
use crate::domain::SessionId;

pub(crate) struct CheckClient {
    pub client: reqwest::Client,
    pub url: String,
    pub token: String,
    pub session: Option<SessionId>,
    pub project: Option<String>,
    pub folder: Option<String>,
    pub host: String,
}

/// Prefer the active local session. Without one, resolve the repository's configured server
/// and the enrolled machine token from `~/.axl`.
pub(crate) fn for_repo(root: &Path, timeout: std::time::Duration) -> Result<CheckClient, String> {
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .ok_or("no HOME")?;
    let env = crate::bridge::project::Env::from_process();
    let dir = AxlDir::new(&home);
    let detected = crate::bridge::project::detect(root, &env, &client::host_from_process());
    let mut headers = reqwest::header::HeaderMap::new();
    let session = crate::hook::guard::find_any_session(&home, &|k| env.get(k).map(str::to_string));
    let (url, token, session_id) = if let Some(session) = session {
        let token = client::read_token_for(env.get("AXL_TOKEN"), &dir, session.server_name())?;
        headers.extend(session.client_headers());
        let id = session.session_id;
        if let Ok(v) = id.to_string().parse() {
            headers.insert(crate::shared::protocol::SESSION_HEADER, v);
        }
        (
            session.server_url.trim_end_matches('/').to_string(),
            token,
            Some(id),
        )
    } else {
        let target = client::target_for(&dir, Some(root)).map_err(|e| e.to_string())?;
        let token = client::read_token_for(env.get("AXL_TOKEN"), &dir, &target.server)?;
        for (name, value) in [(
            crate::shared::protocol::HOST_HEADER,
            client::host_from_process(),
        )] {
            if let Ok(value) = value.parse() {
                headers.insert(name, value);
            }
        }
        if let Some(project) = detected.key.as_deref()
            && let Ok(value) = project.parse()
        {
            headers.insert(crate::shared::protocol::PROJECT_HEADER, value);
        }
        if let Some(folder) = detected.folder.as_deref()
            && let Ok(value) = folder.parse()
        {
            headers.insert(crate::shared::protocol::FOLDER_HEADER, value);
        }
        if let Some(scope) = target.scope.as_deref()
            && let Ok(value) = scope.parse()
        {
            headers.insert(crate::http::scope::SCOPE_HEADER, value);
        }
        (target.url, token, None)
    };
    let host = client::host_from_process();
    let client = reqwest::Client::builder()
        .default_headers(headers)
        .timeout(timeout)
        .build()
        .map_err(|e| format!("http client: {e}"))?;
    Ok(CheckClient {
        client,
        url,
        token,
        session: session_id,
        project: detected.key,
        folder: detected.folder,
        host,
    })
}
