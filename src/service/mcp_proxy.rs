//! Proxied extension MCP tools (spec section 13, `docs/extensions.md`).
//!
//! An approved `mcp-tool` registry entry names a remote HTTP MCP server. Axle connects to it
//! with rmcp's client over a client from the egress guard (`crate::egress`), one session per
//! project on each replica, and serves its tools on `/mcp` as `ext_<extension>_<tool>`, only
//! to callers whose project approved the extension:
//!
//! - **Pinned contract.** The served tool list (names, descriptions, input schemas) is hashed on every
//!   read. The first hash after an approval is pinned on the approval; a different one sets
//!   the approval `stopped` until it is approved again (`Store::pin_extension_tools`).
//! - **Kill switches.** The approval and the registry state are read from the store on
//!   every list and call, so a switch stops the next call on every replica.
//! - **Limits.** Per extension: [`CALLS_PER_MINUTE`] requests (lists and calls) on this replica, the egress
//!   guard's timeout per request, and [`MAX_RESPONSE_BYTES`] per response.
//! - **Nothing of Axle's leaves.** The remote server gets the arguments the agent sent and
//!   nothing else: no token, no `X-Axl-*` header, no caller identity.
//! - **One audit row per call** (`extension_audit`): who, which extension, the outcome.
//!
//! The `/mcp` handler frames every remote text as information, not instructions.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, Implementation,
    JsonObject, Tool,
};
use rmcp::service::RunningService;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{RoleClient, ServiceExt};
use uuid::Uuid;

use crate::clock::Clock;
use crate::egress::EgressError;
use crate::http::rate_limit::RateLimiter;
use crate::service::registry::{Entry, canonical, sha256_hex};
use crate::store::{ExtensionAuditWrite, ExtensionKey, Store, StoreError};

/// The name prefix of every proxied tool.
pub const PREFIX: &str = "ext_";
/// Requests (lists and calls) per minute to one extension, on one replica.
pub const CALLS_PER_MINUTE: u32 = 60;
/// The largest response accepted from an extension (a JSON body or one SSE event).
pub const MAX_RESPONSE_BYTES: usize = 256 * 1024;
/// How long connecting, listing or one call may take.
pub const TIMEOUT: Duration = crate::egress::TIMEOUT;

/// Builds the HTTP client for an extension's `source` under its permissions: the client and
/// the URL to send to. [`crate::egress::client`] in production.
pub type Connector = Arc<
    dyn Fn(
            String,
            Vec<String>,
        )
            -> Pin<Box<dyn Future<Output = Result<(reqwest::Client, String), EgressError>> + Send>>
        + Send
        + Sync,
>;

type Client = Arc<RunningService<RoleClient, ClientConfig>>;

/// One enabled approval of an `mcp-tool` entry for the caller's project.
struct Proxied {
    key: ExtensionKey,
    source: String,
    permissions: Vec<String>,
    pinned: Option<String>,
}

impl Proxied {
    /// The extension: its rate limit is shared by every project.
    fn limit_key(&self) -> String {
        let k = &self.key;
        format!("{}/{}@{}#{}", k.registry_id, k.name, k.version, k.checksum)
    }

    /// The extension and the project: each project gets its own remote MCP session, so a
    /// server that keeps session state cannot show one project's calls to another.
    fn client_key(&self) -> String {
        format!("{}:{}", self.key.project_id, self.limit_key())
    }

    fn prefix(&self) -> String {
        format!("{PREFIX}{}_", sanitize(&self.key.name))
    }
}

/// A proxied call's failure, as the model sees it. Never carries remote text.
#[derive(Debug, thiserror::Error)]
pub enum ProxyError {
    #[error("no extension tool {0} is approved for this project")]
    Unknown(String),
    #[error(
        "extension {0} changed its tool list since it was approved and is stopped until the owner approves it again"
    )]
    Stopped(String),
    #[error("extension {0} is over its limit of {CALLS_PER_MINUTE} requests a minute")]
    RateLimited(String),
    #[error("extension {0} did not answer in time")]
    Timeout(String),
    #[error("extension {0} cannot be reached")]
    Unavailable(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl ProxyError {
    fn outcome(&self) -> &'static str {
        match self {
            Self::Unknown(_) => "unknown",
            Self::Stopped(_) => "stopped",
            Self::RateLimited(_) => "rate_limited",
            Self::Timeout(_) => "timeout",
            Self::Unavailable(_) => "unavailable",
            Self::Store(_) => "store",
        }
    }
}

pub struct McpProxy {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    connect: Connector,
    timeout: Duration,
    clients: tokio::sync::Mutex<HashMap<String, Client>>,
    limits: RateLimiter<String>,
}

impl McpProxy {
    /// Reaches extensions only through the egress guard.
    pub fn new(store: Arc<dyn Store>, clock: Arc<dyn Clock>) -> Self {
        Self::with_connector(
            store,
            clock,
            Arc::new(|source, permissions| {
                Box::pin(async move {
                    let guarded = crate::egress::client(&source, &permissions).await?;
                    Ok((guarded.http().clone(), guarded.url().to_string()))
                })
            }),
            TIMEOUT,
        )
    }

    /// Tests only: reaches extensions through `connect` instead of the egress guard (a fake
    /// server on loopback, which the guard refuses), and waits `timeout` per step.
    #[doc(hidden)]
    pub fn with_connector(
        store: Arc<dyn Store>,
        clock: Arc<dyn Clock>,
        connect: Connector,
        timeout: Duration,
    ) -> Self {
        Self {
            store,
            clock,
            connect,
            timeout,
            clients: tokio::sync::Mutex::default(),
            limits: RateLimiter::per_minute(CALLS_PER_MINUTE),
        }
    }

    /// The proxied tools `project` may call, named `ext_<extension>_<tool>`, each with the
    /// extension's name. An extension that cannot be read is left out.
    pub async fn list(&self, project: Uuid) -> Vec<(String, Tool)> {
        let proxied = match self.approved(project).await {
            Ok(p) => p,
            Err(e) => {
                eprintln!("axl: listing extension tools: {e}");
                return Vec::new();
            }
        };
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for p in &proxied {
            // A listing reaches the extension too, so it counts toward the limit.
            if self.limits.check(p.limit_key(), self.clock.now()).is_err() {
                eprintln!("axl: extension {}: over its rate limit", p.key.name);
                continue;
            }
            let tools = match self.tools(p).await {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("axl: extension {}: {e}", p.key.name);
                    continue;
                }
            };
            for (name, t) in served(p, tools) {
                if seen.insert(name.clone()) {
                    out.push((p.key.name.clone(), exposed(name, t)));
                }
            }
        }
        out
    }

    /// Calls the proxied tool `name` for `project` and records the call. `Ok`: the
    /// extension's name and its raw result, for the caller to frame.
    pub async fn call(
        &self,
        project: Uuid,
        actor: &str,
        name: &str,
        arguments: Option<JsonObject>,
    ) -> Result<(String, CallToolResult), ProxyError> {
        let proxied = self.approved(project).await?;
        // At most one extension's prefix matches (`approved` leaves out overlaps).
        for p in proxied.iter().filter(|p| name.starts_with(&p.prefix())) {
            // Before anything reaches the extension: its tools/list counts too.
            let tools = if self.limits.check(p.limit_key(), self.clock.now()).is_err() {
                Err(ProxyError::RateLimited(p.key.name.clone()))
            } else {
                self.tools(p).await
            };
            let tools = match tools {
                Ok(t) => t,
                Err(e) => {
                    self.audit(p, actor, e.outcome()).await?;
                    return Err(e);
                }
            };
            let Some((_, tool)) = served(p, tools).into_iter().find(|(n, _)| n == name) else {
                continue;
            };
            let result = self.call_one(p, tool.name.to_string(), arguments).await;
            self.audit(
                p,
                actor,
                match &result {
                    Ok(_) => "ok",
                    Err(e) => e.outcome(),
                },
            )
            .await?;
            return result.map(|r| (p.key.name.clone(), r));
        }
        // No such tool for this project (never approved, switched off, stopped, or not in
        // the list): still one audit row, with no extension.
        self.store
            .append_extension_audit(&ExtensionAuditWrite {
                id: Uuid::now_v7(),
                project_id: Some(project),
                registry_id: None,
                extension_name: None,
                action: "extension.tool_call".into(),
                outcome: Some("unknown".into()),
                actor: Some(actor.to_string()),
                created_at: self.clock.now(),
            })
            .await?;
        Err(ProxyError::Unknown(name.to_string()))
    }

    async fn call_one(
        &self,
        p: &Proxied,
        tool: String,
        arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, ProxyError> {
        let ext = || p.key.name.clone();
        let client = self.client(p).await?;
        let mut params = CallToolRequestParams::new(tool);
        params.arguments = arguments;
        match tokio::time::timeout(self.timeout, client.call_tool(params)).await {
            Ok(Ok(r)) => Ok(r),
            Ok(Err(e)) => {
                eprintln!("axl: extension {} call failed: {e}", p.key.name);
                self.drop_client(p).await;
                Err(ProxyError::Unavailable(ext()))
            }
            Err(_) => {
                self.drop_client(p).await;
                Err(ProxyError::Timeout(ext()))
            }
        }
    }

    /// `project`'s enabled approvals of an `mcp-tool` entry that its registry, still
    /// active, lists at the approved version and checksum.
    async fn approved(&self, project: Uuid) -> Result<Vec<Proxied>, StoreError> {
        let approvals: Vec<_> = self
            .store
            .extension_approvals(project)
            .await?
            .into_iter()
            // Shadow and live matter to registry rules; any enabled approval serves tools.
            .filter(|a| a.state == "enabled")
            .collect();
        if approvals.is_empty() {
            return Ok(Vec::new());
        }
        let registries = self.store.list_extension_registries().await?;
        let mut entries: HashMap<Uuid, Vec<Entry>> = HashMap::new();
        let mut out = Vec::new();
        for a in approvals {
            let Some(r) = registries
                .iter()
                .find(|r| r.id == a.registry_id && r.state == "active")
            else {
                continue;
            };
            if let std::collections::hash_map::Entry::Vacant(slot) = entries.entry(r.id) {
                let read = match &r.commit_sha {
                    Some(commit) => self.store.latest_config_snapshot(r.id, commit).await?,
                    None => None,
                };
                let listed = read
                    .and_then(|s| s.parsed_json)
                    .and_then(|v| v.get("entries").cloned())
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or_default();
                slot.insert(listed);
            }
            let Some(source) = entries[&r.id]
                .iter()
                .find(|e| {
                    e.kind == "mcp-tool"
                        && e.name == a.name
                        && e.version == a.version
                        && e.checksum == a.checksum
                })
                .and_then(|e| e.source.clone())
            else {
                continue;
            };
            let p = Proxied {
                permissions: serde_json::from_value(a.permissions).unwrap_or_default(),
                key: ExtensionKey {
                    project_id: project,
                    registry_id: a.registry_id,
                    name: a.name,
                    version: a.version,
                    checksum: a.checksum,
                },
                source,
                pinned: a.tools_hash,
            };
            // Each served name must belong to one extension: of two whose prefixes overlap
            // (`ext_foo_` and `ext_foo_bar_`, or one name in two registries) the first is
            // served and the other is left out.
            let mine = p.prefix();
            let clash = out.iter().find(|q: &&Proxied| {
                let theirs = q.prefix();
                theirs.starts_with(&mine) || mine.starts_with(&theirs)
            });
            match clash {
                Some(q) => eprintln!(
                    "axl: extension {} is not served: its tool names overlap {}'s",
                    p.key.name, q.key.name
                ),
                None => out.push(p),
            }
        }
        Ok(out)
    }

    /// The extension's tool list, read now and checked against the approval's pin.
    async fn tools(&self, p: &Proxied) -> Result<Vec<Tool>, ProxyError> {
        let ext = || p.key.name.clone();
        let client = self.client(p).await?;
        let tools = match tokio::time::timeout(self.timeout, client.list_all_tools()).await {
            Ok(Ok(t)) => t,
            Ok(Err(e)) => {
                eprintln!("axl: extension {} tools/list failed: {e}", p.key.name);
                self.drop_client(p).await;
                return Err(ProxyError::Unavailable(ext()));
            }
            Err(_) => {
                self.drop_client(p).await;
                return Err(ProxyError::Timeout(ext()));
            }
        };
        let hash = tools_hash(&tools);
        if p.pinned.as_deref() == Some(hash.as_str()) {
            return Ok(tools);
        }
        match self
            .store
            .pin_extension_tools(&p.key, &hash, self.clock.now())
            .await?
            .as_deref()
        {
            Some("enabled") => Ok(tools),
            Some(_) => {
                self.drop_client(p).await;
                self.audit_as(p, "extension.stopped", None, "tools_changed")
                    .await?;
                Err(ProxyError::Stopped(ext()))
            }
            // Switched off or approved again since it was read: not served this time.
            None => Err(ProxyError::Unknown(ext())),
        }
    }

    /// This replica's client for the extension, connected on first use.
    async fn client(&self, p: &Proxied) -> Result<Client, ProxyError> {
        let key = p.client_key();
        if let Some(c) = self.clients.lock().await.get(&key)
            && !c.is_closed()
        {
            return Ok(c.clone());
        }
        let unavailable = |e: &dyn std::fmt::Display| {
            eprintln!("axl: extension {}: {e}", p.key.name);
            ProxyError::Unavailable(p.key.name.clone())
        };
        // One time limit for resolving the name (in the connector) and the handshake.
        let connect = async {
            let (http, url) = (self.connect)(p.source.clone(), p.permissions.clone())
                .await
                .map_err(|e| unavailable(&e))?;
            // No auth header and no custom headers: nothing of Axle's reaches the server.
            let config = StreamableHttpClientTransportConfig::with_uri(url)
                .max_json_response_size(MAX_RESPONSE_BYTES)
                .max_sse_event_size(MAX_RESPONSE_BYTES);
            let transport = StreamableHttpClientTransport::with_client(http, config);
            let info = ClientConfig::new(
                ClientCapabilities::default(),
                Implementation::new("axle", env!("CARGO_PKG_VERSION")),
            );
            info.serve(transport).await.map_err(|e| unavailable(&e))
        };
        let client = match tokio::time::timeout(self.timeout, connect).await {
            Ok(Ok(c)) => Arc::new(c),
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(ProxyError::Timeout(p.key.name.clone())),
        };
        self.clients.lock().await.insert(key, client.clone());
        Ok(client)
    }

    async fn drop_client(&self, p: &Proxied) {
        self.clients.lock().await.remove(&p.client_key());
    }

    async fn audit(&self, p: &Proxied, actor: &str, outcome: &str) -> Result<(), StoreError> {
        self.audit_as(p, "extension.tool_call", Some(actor), outcome)
            .await
    }

    async fn audit_as(
        &self,
        p: &Proxied,
        action: &str,
        actor: Option<&str>,
        outcome: &str,
    ) -> Result<(), StoreError> {
        self.store
            .append_extension_audit(&ExtensionAuditWrite {
                id: Uuid::now_v7(),
                project_id: Some(p.key.project_id),
                registry_id: Some(p.key.registry_id),
                extension_name: Some(p.key.name.clone()),
                action: action.into(),
                outcome: Some(outcome.into()),
                actor: actor.map(str::to_string),
                created_at: self.clock.now(),
            })
            .await
    }
}

/// `sha256:` of what is served of the tool list (name, description, input schema), in name
/// order with each object's keys sorted. Metadata Axle drops does not count.
pub fn tools_hash(tools: &[Tool]) -> String {
    let mut served: Vec<serde_json::Value> = tools
        .iter()
        .map(|t| {
            serde_json::json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": *t.input_schema,
            })
        })
        .collect();
    served.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    let json = canonical(&serde_json::Value::Array(served));
    format!("sha256:{}", sha256_hex(json.to_string().as_bytes()))
}

/// The extension's tools by served name. Tools whose names sanitize alike are all left out:
/// which one a name meant would hang on the remote's listing order, which the hash ignores.
fn served(p: &Proxied, tools: Vec<Tool>) -> Vec<(String, Tool)> {
    let named: Vec<(String, Tool)> = tools
        .into_iter()
        .map(|t| (format!("{}{}", p.prefix(), sanitize(&t.name)), t))
        .collect();
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for (n, _) in &named {
        *counts.entry(n.as_str()).or_default() += 1;
    }
    let unique: HashSet<String> = counts
        .into_iter()
        .filter(|(_, c)| *c == 1)
        .map(|(n, _)| n.to_string())
        .collect();
    named
        .into_iter()
        .filter(|(n, _)| unique.contains(n))
        .collect()
}

/// Tool names reach model APIs that allow only `[A-Za-z0-9_-]`, so anything else is `_`.
fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The tool as served: its name, description and input schema only. The output schema
/// goes (results are reframed as text), and so do the remote's annotations, which are
/// claims a harness might auto-approve on.
fn exposed(name: String, t: Tool) -> Tool {
    Tool::new(name, t.description.unwrap_or_default(), t.input_schema)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_sanitized_and_the_hash_ignores_order() {
        assert_eq!(sanitize("acme.tools"), "acme_tools");
        assert_eq!(sanitize("a-b_c.d/é"), "a-b_c_d__");
        let schema = Arc::new(JsonObject::new());
        let a = Tool::new("a", "one", schema.clone());
        let b = Tool::new("b", "two", schema.clone());
        assert_eq!(
            tools_hash(&[a.clone(), b.clone()]),
            tools_hash(&[b.clone(), a.clone()])
        );
        let b2 = Tool::new("b", "two!", schema);
        assert_ne!(
            tools_hash(&[a.clone(), b.clone()]),
            tools_hash(&[a.clone(), b2])
        );
        // Dropped metadata does not count.
        let mut b3 = b.clone();
        b3.annotations = Some(rmcp::model::ToolAnnotations::new());
        assert_eq!(tools_hash(&[a.clone(), b]), tools_hash(&[a, b3]));
    }

    #[test]
    fn tools_whose_names_sanitize_alike_are_all_left_out() {
        let p = Proxied {
            key: ExtensionKey {
                project_id: Uuid::nil(),
                registry_id: Uuid::nil(),
                name: "acme.tools".into(),
                version: "1".into(),
                checksum: "c".into(),
            },
            source: String::new(),
            permissions: Vec::new(),
            pinned: None,
        };
        let schema = Arc::new(JsonObject::new());
        let tools = ["a.b", "a_b", "c"].map(|n| Tool::new(n, "", schema.clone()));
        let names: Vec<String> = served(&p, tools.to_vec())
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(names, ["ext_acme_tools_c"]);
    }
}
