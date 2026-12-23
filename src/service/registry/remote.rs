//! Remote registry extensions (spec section 8, `docs/extensions.md`): `fact` providers and
//! `action` handlers. Both are called the same way, through [`Remote::post`]:
//!
//! - a client from the egress guard (`crate::egress`), so https on 443 to a `net:` host of the
//!   approval, public addresses only, no redirect, no proxy, its timeout;
//! - [`CALLS_PER_MINUTE`] calls per extension on each replica, and a response size cap;
//! - the body HMAC-signed with the registry's own secret (`axl registry secret`, sealed under
//!   `AXL_SECRET_KEY`): `X-Axle-Timestamp`, `X-Axle-Signature: sha256=<HMAC of timestamp + "."
//!   + body>` and `X-Axle-Delivery`. Without a secret nothing is sent;
//! - nothing of Axle's: no token, no forge credential, no `X-Axl-*` header.
//!
//! [`RegistryFacts`] is the one compiled-in observer extension (key `registry`): for each
//! project the PR is linked to, it posts the PR fields the approval permits to each approved
//! fact provider and stores the typed answer at `extra.registry.<project>.<extension>`, where
//! only registry rules read it (`fact.<extension>.<field>`). A late, failed, oversize or
//! mistyped answer leaves the fact out; it never fails the observe.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use super::packs::approved;
use crate::clock::Clock;
use crate::delivery::engine::extend::{ExtensionError, ObserverExtension};
use crate::delivery::engine::model::PrSnapshot;
use crate::delivery::links::RepoRef;
use crate::delivery::seal::{self, SecretKey};
use crate::domain::ProjectId;
use crate::http::rate_limit::RateLimiter;
use crate::service::mcp_proxy::Connector;
use crate::store::{BranchSide, ExtensionAuditWrite, Store, StoreError};

/// The observer extension's key in `PrSnapshot::extra`.
pub const FACTS_KEY: &str = "registry";
/// Calls per minute to one extension, on one replica.
pub const CALLS_PER_MINUTE: u32 = 60;
/// The largest fact answer kept, per extension.
pub const MAX_FACT_BYTES: usize = 16 * 1024;
/// How long one fact provider may take: inside the observer's 5 s, so one slow provider
/// leaves only its own facts out.
pub const FACT_TIMEOUT: Duration = Duration::from_secs(4);
/// How long a fact answer is reused for the same request.
pub const FACT_TTL: time::Duration = time::Duration::minutes(5);
/// The longest string fact and the most items in a list fact.
const MAX_FACT_STRING: usize = 1024;
const MAX_FACT_ITEMS: usize = 100;

/// Why a remote call sent nothing or failed. Never carries remote text.
#[derive(Debug, thiserror::Error)]
pub enum RemoteError {
    #[error("no signing secret is set for the registry (axl registry secret)")]
    NoSecret,
    #[error("over its limit of {CALLS_PER_MINUTE} calls a minute")]
    RateLimited,
    #[error("refused by the egress guard: {0}")]
    Egress(String),
    #[error("did not answer in time")]
    Timeout,
    #[error("cannot be reached")]
    Unavailable,
    #[error("answered HTTP {0}")]
    Status(u16),
    #[error("answered more than the size cap")]
    TooLarge,
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl RemoteError {
    pub fn class(&self) -> &'static str {
        match self {
            Self::NoSecret => "no_secret",
            Self::RateLimited => "rate_limited",
            Self::Egress(_) => "egress",
            Self::Timeout => "timeout",
            Self::Unavailable => "unavailable",
            Self::Status(_) => "status",
            Self::TooLarge => "too_large",
            Self::Store(_) => "store",
        }
    }
}

/// One approved remote entry, as called: what the owner approved, not what it asks now.
#[derive(Debug, Clone)]
pub struct Approved {
    pub registry_id: Uuid,
    pub name: String,
    pub version: String,
    pub checksum: String,
    pub source: String,
    pub permissions: Vec<String>,
}

/// `project`'s enabled approvals of `kind` (`fact` or `action`) that an active registry
/// still lists at the approved version and checksum.
pub async fn approved_remote(
    store: &dyn Store,
    project: ProjectId,
    kind: &str,
) -> Result<Vec<Approved>, StoreError> {
    // A folded project's approvals are its survivor's.
    let project = store.get_project(project).await?.map_or(project, |p| p.id);
    Ok(approved(store, project, kind)
        .await?
        .into_iter()
        .filter_map(|(e, a)| {
            Some(Approved {
                registry_id: a.registry_id,
                name: e.name,
                version: e.version,
                checksum: e.checksum,
                source: e.source?,
                permissions: serde_json::from_value(a.permissions).unwrap_or_default(),
            })
        })
        .collect())
}

/// `project`'s enabled `event-sink` approvals that an active registry still lists at the
/// approved version and checksum, each with the event types its entry lists (the checksum
/// covers them, so they are the approved set) and when it was last approved or switched.
pub async fn approved_event_sinks(
    store: &dyn Store,
    project: ProjectId,
) -> Result<Vec<(Approved, Vec<String>, OffsetDateTime)>, StoreError> {
    Ok(approved(store, project, "event-sink")
        .await?
        .into_iter()
        .filter_map(|(e, a)| {
            let events = serde_json::from_value(e.fields.get("events")?.clone()).ok()?;
            Some((
                Approved {
                    registry_id: a.registry_id,
                    name: e.name,
                    version: e.version,
                    checksum: e.checksum,
                    source: e.source?,
                    permissions: serde_json::from_value(a.permissions).unwrap_or_default(),
                },
                events,
                a.updated_at,
            ))
        })
        .collect())
}

/// The signed, guarded, rate-limited HTTP path every remote extension call takes.
pub struct Remote {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    key: Option<SecretKey>,
    connect: Connector,
    limits: RateLimiter<String>,
}

impl Remote {
    /// Reaches extensions only through the egress guard.
    pub fn new(store: Arc<dyn Store>, clock: Arc<dyn Clock>, key: Option<SecretKey>) -> Self {
        Self::with_connector(
            store,
            clock,
            key,
            Arc::new(|source, permissions| {
                Box::pin(async move {
                    let guarded = crate::egress::client(&source, &permissions).await?;
                    Ok((guarded.http().clone(), guarded.url().to_string()))
                })
            }),
        )
    }

    /// Tests only: reaches extensions through `connect` instead of the egress guard.
    #[doc(hidden)]
    pub fn with_connector(
        store: Arc<dyn Store>,
        clock: Arc<dyn Clock>,
        key: Option<SecretKey>,
        connect: Connector,
    ) -> Self {
        Self {
            store,
            clock,
            key,
            connect,
            limits: RateLimiter::per_minute(CALLS_PER_MINUTE),
        }
    }

    pub fn store(&self) -> &Arc<dyn Store> {
        &self.store
    }

    /// Posts `body` to `ext`, signed, as delivery `delivery`; the answer's bytes (at most
    /// `cap`) on a 2xx. With no `cap` the answer's body is not read: the status decides.
    pub async fn post(
        &self,
        ext: &Approved,
        body: &Value,
        delivery: &str,
        cap: Option<usize>,
    ) -> Result<Vec<u8>, RemoteError> {
        let now = self.clock.now();
        let limit = format!(
            "{}/{}@{}#{}",
            ext.registry_id, ext.name, ext.version, ext.checksum
        );
        let key = self.key.as_ref().ok_or(RemoteError::NoSecret)?;
        let sealed = self
            .store
            .registry_secret(ext.registry_id)
            .await?
            .ok_or(RemoteError::NoSecret)?;
        let secret = seal::open(key, &sealed).ok_or(RemoteError::NoSecret)?;
        if self.limits.check(limit, now).is_err() {
            return Err(RemoteError::RateLimited);
        }
        let (http, url) = (self.connect)(ext.source.clone(), ext.permissions.clone())
            .await
            .map_err(|e| RemoteError::Egress(e.to_string()))?;
        let bytes = serde_json::to_vec(body).unwrap_or_default();
        let at = now.unix_timestamp();
        // Only these headers: nothing of Axle's identity or credentials leaves.
        let mut resp = http
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header("X-Axle-Timestamp", at.to_string())
            .header("X-Axle-Signature", seal::sign(&secret, at, &bytes))
            .header("X-Axle-Delivery", delivery)
            .body(bytes)
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    RemoteError::Timeout
                } else {
                    RemoteError::Unavailable
                }
            })?;
        if !resp.status().is_success() {
            return Err(RemoteError::Status(resp.status().as_u16()));
        }
        let Some(cap) = cap else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|_| RemoteError::Unavailable)? {
            out.extend_from_slice(&chunk);
            if out.len() > cap {
                return Err(RemoteError::TooLarge);
            }
        }
        Ok(out)
    }

    /// One `extension_audit` row for a call (no payload).
    pub async fn audit(
        &self,
        project: Uuid,
        ext: &Approved,
        action: &str,
        outcome: &str,
    ) -> Result<(), StoreError> {
        self.store
            .append_extension_audit(&ExtensionAuditWrite {
                id: Uuid::now_v7(),
                project_id: Some(project),
                registry_id: Some(ext.registry_id),
                extension_name: Some(ext.name.clone()),
                action: action.into(),
                outcome: Some(outcome.into()),
                actor: Some("engine".into()),
                created_at: self.clock.now(),
            })
            .await
    }
}

/// The PR's key, always sent: what the call is about.
pub fn pr_key(host: &str, repo: &str, number: i64, head_sha: &str) -> Value {
    json!({ "host": host, "repo": repo, "number": number, "head_sha": head_sha })
}

/// What a fact provider receives: the PR key, plus the fields its approval permits.
pub fn fact_request(ext: &Approved, s: &PrSnapshot) -> Value {
    let c = &s.change;
    let mut body = json!({
        "schema": "axle.fact/1",
        "extension": ext.name,
        "version": ext.version,
        "pr": pr_key(&s.repo.host, &s.repo.path, c.number, &c.head_sha),
    });
    let has = |w: &str| ext.permissions.iter().any(|p| p == w);
    if has("pr.read_meta") {
        body["meta"] = json!({
            "title": c.title,
            "author": c.author.as_ref().map(|a| &a.login),
            "draft": c.draft,
            "base": c.target_branch,
            "head": c.source_branch,
            "merge_state": c.merge_state.as_str(),
            "ci": s.checks.rollup.as_str(),
        });
    }
    if has("pr.read_files") {
        body["files"] = json!(
            c.files
                .iter()
                .map(
                    |f| json!({"path": f.path, "additions": f.additions, "deletions": f.deletions})
                )
                .collect::<Vec<_>>()
        );
        body["files_complete"] = json!(c.files_complete);
    }
    body
}

fn scalar(v: &Value) -> bool {
    match v {
        Value::Bool(_) | Value::Number(_) => true,
        Value::String(s) => s.chars().count() <= MAX_FACT_STRING,
        _ => false,
    }
}

/// The typed facts of an answer: a JSON object whose keys are `[a-z0-9_-]{1,64}` and whose
/// values are a boolean, a number, a string (at most 1,024 characters) or a list of those
/// (at most 100). Anything else is dropped field by field; an answer that is not an object
/// or is over [`MAX_FACT_BYTES`] gives nothing.
pub fn typed_facts(bytes: &[u8]) -> Option<Map<String, Value>> {
    if bytes.len() > MAX_FACT_BYTES {
        return None;
    }
    let Ok(Value::Object(m)) = serde_json::from_slice(bytes) else {
        return None;
    };
    Some(
        m.into_iter()
            .filter(|(k, v)| {
                (1..=64).contains(&k.len())
                    && k.bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_".contains(&b))
                    && match v {
                        Value::Array(a) => a.len() <= MAX_FACT_ITEMS && a.iter().all(scalar),
                        one => scalar(one),
                    }
            })
            .collect(),
    )
}

/// A fact answer and when it was read.
type Cached = (OffsetDateTime, Map<String, Value>);

/// The compiled-in fact observer (key [`FACTS_KEY`]).
pub struct RegistryFacts {
    remote: Arc<Remote>,
    /// Answers by request digest, with when they were read.
    cache: Mutex<HashMap<String, Cached>>,
    clock: Arc<dyn Clock>,
}

impl RegistryFacts {
    pub fn new(remote: Arc<Remote>, clock: Arc<dyn Clock>) -> Self {
        Self {
            remote,
            cache: Mutex::default(),
            clock,
        }
    }

    async fn facts(&self, project: ProjectId, ext: Approved, s: &PrSnapshot) -> Option<Value> {
        let body = fact_request(&ext, s);
        let digest = crate::service::registry::sha256_hex(
            format!(
                "{project}\n{}\n{}\n{}\n{body}",
                ext.registry_id, ext.name, ext.checksum
            )
            .as_bytes(),
        );
        let now = self.clock.now();
        {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.retain(|_, (at, _)| now - *at < FACT_TTL);
            if let Some((_, facts)) = cache.get(&digest) {
                return Some(Value::Object(facts.clone()));
            }
        }
        let delivery = Uuid::now_v7().to_string();
        let call = self
            .remote
            .post(&ext, &body, &delivery, Some(MAX_FACT_BYTES));
        let facts = match tokio::time::timeout(FACT_TIMEOUT, call).await {
            Ok(Ok(bytes)) => typed_facts(&bytes)?,
            Ok(Err(e)) => {
                eprintln!("axl: fact provider {}: {e}", ext.name);
                return None;
            }
            Err(_) => {
                eprintln!("axl: fact provider {}: did not answer in time", ext.name);
                return None;
            }
        };
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(digest, (now, facts.clone()));
        Some(Value::Object(facts))
    }
}

#[async_trait]
impl ObserverExtension for RegistryFacts {
    fn key(&self) -> &'static str {
        FACTS_KEY
    }

    async fn extend(&self, repo: &RepoRef, s: &PrSnapshot) -> Result<Value, ExtensionError> {
        let store = self.remote.store().clone();
        let fail = |e: StoreError| ExtensionError::new("store", e.to_string());
        // Facts go only to the projects the PR is linked in, each under its own approvals.
        let mut projects: Vec<ProjectId> = store
            .prs_by_branch(&repo.to_string(), &s.change.source_branch, BranchSide::Head)
            .await
            .map_err(fail)?
            .into_iter()
            .filter(|p| p.number == Some(s.change.number))
            .map(|p| p.project_id)
            .collect();
        projects.sort_by_key(|p| p.as_uuid());
        projects.dedup();
        let mut calls = Vec::new();
        for project in projects {
            let approved = approved_remote(&*store, project, "fact")
                .await
                .map_err(fail)?;
            // One name in two registries would share a slot: both are left out.
            let named = |n: &str| approved.iter().filter(|a| a.name == n).count();
            let unique: Vec<Approved> = approved
                .iter()
                .filter(|a| named(&a.name) == 1)
                .cloned()
                .collect();
            for ext in unique {
                calls.push(async move {
                    let name = ext.name.clone();
                    (project, name, self.facts(project, ext, s).await)
                });
            }
        }
        let mut out = Map::new();
        for (project, name, facts) in futures_util::future::join_all(calls).await {
            if let Some(facts) = facts {
                let slot = out
                    .entry(project.as_uuid().to_string())
                    .or_insert_with(|| Value::Object(Map::new()));
                slot[name.as_str()] = facts;
            }
        }
        Ok(Value::Object(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn facts_are_typed_and_capped() {
        let m = typed_facts(
            br#"{"denied": 2, "ok": true, "names": ["a", 1], "Bad": 1, "a.b": 1,
                 "nested": {"x": 1}, "deep": [[1]], "s": "x"}"#,
        )
        .unwrap();
        let keys: Vec<&str> = m.keys().map(String::as_str).collect();
        assert_eq!(keys, ["denied", "names", "ok", "s"]);
        assert!(typed_facts(b"[1]").is_none());
        let big = format!("{{\"s\": \"{}\"}}", "x".repeat(MAX_FACT_BYTES));
        assert!(typed_facts(big.as_bytes()).is_none());
        let long = format!("{{\"s\": \"{}\"}}", "x".repeat(MAX_FACT_STRING + 1));
        assert!(typed_facts(long.as_bytes()).unwrap().is_empty());
    }
}
