//! `axl wake explain`: read the retained wake decision history.
use crate::client::{AxlDir, read_token, resolve_server_url_with_warning};
use serde_json::Value;
use std::io::Write;
use std::path::PathBuf;

pub enum WakeArgs {
    Explain {
        task: Option<String>,
        session: Option<String>,
        limit: u32,
    },
}
pub struct WakeEnv {
    pub home: PathBuf,
    pub server_url: Option<String>,
    pub token: Option<String>,
}

pub async fn run(args: WakeArgs, env: &WakeEnv, out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    match send(args, env).await {
        Ok(body) => {
            for row in body["rows"].as_array().into_iter().flatten() {
                let task = row["task"].as_str().unwrap_or("-");
                let session = row["session"].as_str().unwrap_or("-");
                let reason = row["reason"].as_str().unwrap_or("sent");
                let _ = writeln!(
                    out,
                    "{}  {}  {}  task={} session={}  {}",
                    row["at"].as_str().unwrap_or(""),
                    row["trigger"].as_str().unwrap_or(""),
                    row["outcome"].as_str().unwrap_or(""),
                    task,
                    session,
                    reason
                );
            }
            0
        }
        Err(why) => {
            let _ = writeln!(err, "axl: {why}");
            1
        }
    }
}

async fn send(args: WakeArgs, env: &WakeEnv) -> Result<Value, String> {
    let WakeArgs::Explain {
        task,
        session,
        limit,
    } = args;
    if task.is_none() && session.is_none() {
        return Err("provide --task or --session".into());
    }
    let dir = AxlDir::new(&env.home);
    let (base, _) = resolve_server_url_with_warning(env.server_url.as_deref(), &dir);
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    if let Some(task) = task {
        query.append_pair("task", &task);
    }
    if let Some(session) = session {
        query.append_pair("session", &session);
    }
    query.append_pair("limit", &limit.clamp(1, 100).to_string());
    let token = read_token(env.token.as_deref(), &dir)
        .map_err(|e| format!("no agent token ({e}); run `axl login`"))?;
    let mut req = super::host::http()
        .map_err(|e| e.to_string())?
        .get(format!("{base}/v1/engine/wake/explain?{}", query.finish()))
        .bearer_auth(token);
    if let Some(scope) = crate::client::target_or_default(&dir, None).0.scope {
        req = req.header(crate::shared::protocol::SCOPE_HEADER, scope);
    }
    let response = req
        .send()
        .await
        .map_err(|e| format!("cannot reach {base}: {e}"))?;
    let status = response.status();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    if status.is_success() {
        Ok(body)
    } else {
        Err(super::host::server_error(status, &body).to_string())
    }
}
