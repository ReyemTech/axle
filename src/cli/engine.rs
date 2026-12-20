//! `axl engine activity|shadow|rules|set-rule`: the delivery engine's decision log, shadow
//! comparisons and rule owners over `/v1/engine/*`. Reads send this machine's agent token;
//! `set-rule` needs the owner, so it sends `AXL_ADMIN_SECRET`.

use std::io::Write;
use std::path::PathBuf;

use serde_json::{Value, json};

use crate::client::{AxlDir, read_token, resolve_server_url_with_warning};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineArgs {
    Activity {
        repo: Option<String>,
        pr: Option<i64>,
        rule: Option<String>,
        outcome: Option<String>,
        limit: Option<u32>,
        cursor: Option<String>,
    },
    Shadow {
        repo: Option<String>,
        rule: Option<String>,
        limit: Option<u32>,
        cursor: Option<String>,
    },
    Rules {
        project: Option<String>,
    },
    SetRule {
        rule: String,
        owner: String,
        project: Option<String>,
    },
}

/// What the command reads from the process.
pub struct EngineEnv {
    pub home: PathBuf,
    /// `AXL_SERVER_URL`, `AXL_TOKEN`, `AXL_ADMIN_SECRET`.
    pub server_url: Option<String>,
    pub token: Option<String>,
    pub admin_secret: Option<String>,
}

/// Runs the command; the exit code (0 or 1).
pub async fn run(
    args: EngineArgs,
    env: &EngineEnv,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    match send(&args, env).await {
        Ok(body) => {
            print(&args, &body, out);
            0
        }
        Err(why) => {
            let _ = writeln!(err, "axl: {why}");
            1
        }
    }
}

fn query(pairs: &[(&str, Option<String>)]) -> String {
    let mut q = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        if let Some(v) = v {
            q.append_pair(k, v);
        }
    }
    match q.finish() {
        q if q.is_empty() => q,
        q => format!("?{q}"),
    }
}

async fn send(args: &EngineArgs, env: &EngineEnv) -> Result<Value, String> {
    let dir = AxlDir::new(&env.home);
    let (base, _) = resolve_server_url_with_warning(env.server_url.as_deref(), &dir);
    let client = super::host::http().map_err(|e| e.to_string())?;
    let req = match args {
        EngineArgs::Activity {
            repo,
            pr,
            rule,
            outcome,
            limit,
            cursor,
        } => client.get(format!(
            "{base}/v1/engine/activity{}",
            query(&[
                ("repo", repo.clone()),
                ("pr", pr.map(|n| n.to_string())),
                ("rule", rule.clone()),
                ("outcome", outcome.clone()),
                ("limit", limit.map(|n| n.to_string())),
                ("cursor", cursor.clone()),
            ])
        )),
        EngineArgs::Shadow {
            repo,
            rule,
            limit,
            cursor,
        } => client.get(format!(
            "{base}/v1/engine/shadow{}",
            query(&[
                ("repo", repo.clone()),
                ("rule", rule.clone()),
                ("limit", limit.map(|n| n.to_string())),
                ("cursor", cursor.clone()),
            ])
        )),
        EngineArgs::Rules { project } => client.get(format!(
            "{base}/v1/engine/rules{}",
            query(&[("project", project.clone())])
        )),
        EngineArgs::SetRule {
            rule,
            owner,
            project,
        } => {
            let secret = env
                .admin_secret
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("set-rule needs the owner: set AXL_ADMIN_SECRET")?;
            client
                // A rule id is `[a-z0-9_.-]`: nothing to escape in a path.
                .put(format!("{base}/v1/engine/rules/{rule}"))
                .header(crate::shared::protocol::SECRET_HEADER, secret)
                .json(&json!({ "owner": owner, "project": project }))
        }
    };
    let req = if matches!(args, EngineArgs::SetRule { .. }) {
        req
    } else {
        let token = read_token(env.token.as_deref(), &dir)
            .map_err(|e| format!("no agent token ({e}); run `axl login`"))?;
        req.bearer_auth(token)
    };
    // The scope `axl scope use` selected, for a token granted several.
    let req = match crate::client::target_or_default(&dir, None).0.scope {
        Some(scope) => req.header(crate::shared::protocol::SCOPE_HEADER, scope),
        None => req,
    };
    let res = req
        .send()
        .await
        .map_err(|e| format!("cannot reach {base}: {e}"))?;
    let status = res.status();
    let body: Value = res.json().await.unwrap_or(Value::Null);
    if status.is_success() {
        Ok(body)
    } else {
        Err(super::host::server_error(status, &body).to_string())
    }
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn pr(v: &Value) -> String {
    format!("{}#{}", s(&v["pr"], "repo"), v["pr"]["number"])
}

fn print(args: &EngineArgs, body: &Value, out: &mut dyn Write) {
    let rows = body["rows"].as_array().cloned().unwrap_or_default();
    match args {
        EngineArgs::Activity { .. } => {
            for r in &rows {
                let _ = writeln!(
                    out,
                    "{}  {}  {}  {} {}  {}",
                    s(r, "first_seen_at"),
                    pr(r),
                    s(r, "rule"),
                    s(r, "decision"),
                    s(r, "outcome"),
                    s(r, "reason"),
                );
            }
        }
        EngineArgs::Shadow { .. } => {
            let c = &body["counts"];
            let _ = writeln!(
                out,
                "match {}  engine_only {}  old_only {}  mismatch {}",
                c["match"], c["engine_only"], c["old_only"], c["mismatch"]
            );
            for r in &rows {
                let _ = writeln!(
                    out,
                    "{}  {}  {}  {}  engine: {}  old: {}",
                    s(r, "last_seen_at"),
                    s(r, "verdict"),
                    pr(r),
                    s(r, "rule"),
                    s(r, "engine_reason"),
                    s(r, "old_reason"),
                );
            }
        }
        EngineArgs::Rules { .. } => {
            for r in body["rules"].as_array().into_iter().flatten() {
                let settings = r["settings"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(serde_json::Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ");
                let configuration = s(r, "configuration");
                let _ = writeln!(out, "{}  {}  {}", s(r, "id"), s(r, "owner"), s(r, "why"));
                let _ = writeln!(out, "  {}", s(r, "description"));
                if !settings.is_empty() {
                    let _ = writeln!(out, "  settings: {settings}");
                }
                if !configuration.is_empty() {
                    let _ = writeln!(out, "  project configuration: {configuration}");
                }
            }
        }
        EngineArgs::SetRule { rule, owner, .. } => {
            let what = if body["changed"] == json!(true) {
                "set"
            } else {
                "already set"
            };
            let _ = writeln!(out, "{rule}: {owner} ({what})");
        }
    }
    if let Some(next) = body["next_cursor"].as_str() {
        let _ = writeln!(out, "more: --cursor {next}");
    }
}

#[cfg(test)]
mod tests {
    use super::query;

    #[test]
    fn query_skips_absent_values_and_escapes() {
        assert_eq!(query(&[("repo", None)]), "");
        assert_eq!(
            query(&[
                ("repo", Some("acme/web".into())),
                ("pr", None),
                ("cursor", Some("1_a b".into()))
            ]),
            "?repo=acme%2Fweb&cursor=1_a+b"
        );
    }
}
