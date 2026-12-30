//! `axl effects list|retry`: inspect and retry dead durable side effects as the owner.
use serde::Deserialize;
use serde_json::json;

use crate::cli::host::{Credential, GrantAsk, HostEnv, http, owner_credential_for, server_error};
use crate::client::{AxlDir, ClientError, resolve_host, resolve_server_url};

const EFFECTS_ASK: GrantAsk = GrantAsk {
    purpose: "effects",
    what: "this effects review",
    rerun: "axl effects list",
    noun: "effects review",
};

#[derive(Debug, Clone, Deserialize)]
pub struct EffectRow {
    pub id: String,
    pub kind: String,
    pub key: String,
    pub state: String,
    pub attempts: i64,
    pub max_attempts: i64,
    pub next_attempt_at: String,
    pub last_error_class: Option<String>,
    /// Why this dead row cannot be retried; absent from older servers.
    #[serde(default)]
    pub retry_refusal: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ListReply {
    effects: Vec<EffectRow>,
}

#[derive(Debug, Clone)]
pub enum EffectsCommand {
    List,
    Retry(String),
}

/// Runs one owner-only effects command. `json` keeps stdout machine-readable.
pub async fn run(
    env: &mut HostEnv<'_>,
    command: EffectsCommand,
    json: bool,
    no_browser: bool,
    server_url: Option<&str>,
) -> Result<(), ClientError> {
    let dir = AxlDir::new(&env.home);
    let base = resolve_server_url(server_url, &dir)
        .trim_end_matches('/')
        .to_string();
    let (host, _) = resolve_host(None, Some(&dir));
    let client = http()?;
    let credential =
        owner_credential_for(env, &client, &base, &host, no_browser, &EFFECTS_ASK).await?;
    match command {
        EffectsCommand::List => {
            let value = request(&client, &base, "/v1/admin/effects", &credential, false).await?;
            let reply: ListReply = serde_json::from_value(value.clone()).map_err(|e| {
                ClientError::Server(format!("unexpected answer from /v1/admin/effects: {e}"))
            })?;
            if json {
                writeln!(
                    env.out,
                    "{}",
                    serde_json::to_string_pretty(&value).unwrap_or_default()
                )?;
            } else if reply.effects.is_empty() {
                writeln!(env.out, "No effects are stuck or dead.")?;
            } else {
                writeln!(
                    env.out,
                    "{:<36} {:<24} {:<10} {:>8}  {:<24} ERROR",
                    "ID", "KIND", "STATE", "ATTEMPTS", "NEXT ATTEMPT"
                )?;
                for effect in reply.effects {
                    writeln!(
                        env.out,
                        "{:<36} {:<24} {:<10} {:>4}/{:<3}  {:<24} {}",
                        effect.id,
                        effect.kind,
                        effect.state,
                        effect.attempts,
                        effect.max_attempts,
                        effect.next_attempt_at,
                        effect.last_error_class.as_deref().unwrap_or("—")
                    )?;
                    if let Some(reason) = &effect.retry_refusal {
                        writeln!(env.out, "{:<36} not retryable: {reason}", "")?;
                    }
                }
            }
        }
        EffectsCommand::Retry(id) => {
            let path = format!("/v1/admin/effects/{id}/retry");
            let value = request(&client, &base, &path, &credential, true).await?;
            if json {
                writeln!(
                    env.out,
                    "{}",
                    serde_json::to_string_pretty(&value).unwrap_or_default()
                )?;
            } else {
                writeln!(
                    env.out,
                    "Effect {id} requeued. Its handler will recheck current domain state."
                )?;
            }
        }
    }
    Ok(())
}

async fn request(
    client: &reqwest::Client,
    base: &str,
    path: &str,
    credential: &Credential,
    post: bool,
) -> Result<serde_json::Value, ClientError> {
    let url = format!("{base}{path}");
    let mut request = if post {
        client.post(&url).json(&json!({}))
    } else {
        client.get(&url)
    };
    request = match credential {
        Credential::Grant(grant) => request.bearer_auth(grant),
        Credential::Secret(secret) => {
            request.header(crate::shared::protocol::SECRET_HEADER, secret)
        }
    };
    let response = request
        .send()
        .await
        .map_err(|e| ClientError::Http(format!("cannot reach {url}: {e}")))?;
    crate::version::notice_once(base, response.headers());
    let status = response.status();
    let body = response.json().await.unwrap_or(serde_json::Value::Null);
    if status.is_success() {
        Ok(body)
    } else {
        Err(server_error(status, &body))
    }
}
