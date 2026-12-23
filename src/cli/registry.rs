//! `axl registry add|list|refresh|disable|remove|secret` (`docs/extensions.md`): the owner's
//! extension registry subscriptions, on the server's `/v1/admin/registry*` routes. Like
//! `axl github`, every command acts as the owner: with `AXL_ADMIN_SECRET`, else a `github`
//! owner grant approved in the browser.

use std::fmt::Write as _;

use serde_json::{Value, json};

use super::github::{GithubEnv, OwnerClient};
use crate::client::ClientError;

pub enum RegistryCommand {
    /// `owner/repo[@rev]`.
    Add(String),
    List,
    Refresh(String),
    Disable(String),
    Remove(String),
    /// A new signing secret for the registry's remote calls.
    Secret(String),
}

/// Runs one command and prints its answer (the server's JSON with `json`).
pub async fn run(
    env: &mut GithubEnv<'_>,
    command: RegistryCommand,
    json_out: bool,
    no_browser: bool,
) -> Result<Value, ClientError> {
    let client = OwnerClient::connect(env, no_browser).await?;
    let answer = match &command {
        RegistryCommand::List => client.get("/v1/admin/registry").await?,
        RegistryCommand::Add(repo) => {
            client
                .post("/v1/admin/registry", &json!({ "repo": repo }))
                .await?
        }
        RegistryCommand::Refresh(repo) => post(&client, "refresh", repo).await?,
        RegistryCommand::Disable(repo) => post(&client, "disable", repo).await?,
        RegistryCommand::Remove(repo) => post(&client, "remove", repo).await?,
        RegistryCommand::Secret(repo) => post(&client, "secret", repo).await?,
    };
    let text = if json_out {
        format!(
            "{}\n",
            serde_json::to_string_pretty(&answer).unwrap_or_default()
        )
    } else {
        match &answer {
            Value::Array(list) if list.is_empty() => "No registries.\n".to_string(),
            Value::Array(list) => list.iter().map(render).collect(),
            one if one.get("secret").is_some() => format!(
                "Signing secret for {} (shown once; fingerprint {}):\n{}\n",
                one["repo"].as_str().unwrap_or_default(),
                one["fingerprint"].as_str().unwrap_or_default(),
                one["secret"].as_str().unwrap_or_default(),
            ),
            one => render(one),
        }
    };
    let _ = env.out.write_all(text.as_bytes());
    Ok(answer)
}

async fn post(client: &OwnerClient, verb: &str, repo: &str) -> Result<Value, ClientError> {
    client
        .post(
            &format!("/v1/admin/registry/{verb}"),
            &json!({ "repo": repo }),
        )
        .await
}

/// One registry: a header line, then one line per entry.
pub fn render(r: &Value) -> String {
    let s = |v: &Value, k: &str| v[k].as_str().unwrap_or_default().to_string();
    let commit = s(r, "commit");
    let mut out = format!(
        "{}{}  {}  commit {}\n",
        s(r, "repo"),
        r["rev"]
            .as_str()
            .map(|v| format!("@{v}"))
            .unwrap_or_default(),
        s(r, "state"),
        commit.get(..12).unwrap_or(&commit),
    );
    let entries = r["entries"].as_array().cloned().unwrap_or_default();
    if entries.is_empty() {
        out.push_str("  no extensions\n");
    }
    let list = |v: &Value| {
        v.as_array()
            .map(|p| {
                p.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default()
    };
    for e in entries {
        let perms = list(&e["permissions"]);
        // An event sink's event types: what leaves the server once a project approves it.
        let events = list(&e["events"]);
        let _ = writeln!(
            out,
            "  {} {}  {}  untrusted{}{}",
            s(&e, "name"),
            s(&e, "version"),
            s(&e, "kind"),
            if perms.is_empty() {
                String::new()
            } else {
                format!("  permissions: {perms}")
            },
            if events.is_empty() {
                String::new()
            } else {
                format!("  events: {events}")
            }
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_entries_with_their_permissions() {
        let text = render(&json!({
            "repo": "acme/registry", "rev": "v1", "state": "active",
            "commit": "0123456789abcdef0123456789abcdef01234567",
            "entries": [{"name": "acme.scan", "version": "0.4.0", "kind": "fact",
                         "permissions": ["pr.read_meta", "net:api.acme.dev"]}]
        }));
        assert_eq!(
            text,
            "acme/registry@v1  active  commit 0123456789ab\n  acme.scan 0.4.0  fact  untrusted  permissions: pr.read_meta, net:api.acme.dev\n"
        );
    }

    #[test]
    fn renders_an_event_sinks_events() {
        let text = render(&json!({
            "repo": "acme/registry", "state": "active", "commit": "abc",
            "entries": [{"name": "acme.hook", "version": "1", "kind": "event-sink",
                         "permissions": ["net:hooks.acme.dev"],
                         "events": ["task.changed", "request.created"]}]
        }));
        assert!(
            text.contains("event-sink  untrusted  permissions: net:hooks.acme.dev  events: task.changed, request.created\n"),
            "{text}"
        );
    }
}
