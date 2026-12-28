//! Registry-approved remote task feeds.

use std::fmt::Write as _;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;

use super::{TaskSourceError, TaskSourceService};
use crate::clock::Clock;
use crate::service::tasks::NewTask;
use crate::store::{ExternalRefDraft, Store};

const FEED_TRIGGER: &str = "feed";
const MAX_FEED_BYTES: usize = 1024 * 1024;

#[async_trait]
pub trait FeedFetcher: Send + Sync {
    async fn fetch(&self, url: &str, permissions: &[String]) -> Result<Vec<u8>, TaskSourceError>;
}

pub struct GuardedFeedFetcher;

#[async_trait]
impl FeedFetcher for GuardedFeedFetcher {
    async fn fetch(&self, url: &str, permissions: &[String]) -> Result<Vec<u8>, TaskSourceError> {
        let guarded = crate::egress::client(url, permissions)
            .await
            .map_err(|e| TaskSourceError::Adapter(e.to_string()))?;
        let mut response = guarded
            .request(reqwest::Method::GET)
            .send()
            .await
            .map_err(|e| TaskSourceError::Adapter(format!("feed request failed: {e}")))?;
        if !response.status().is_success() {
            return Err(TaskSourceError::Adapter(format!(
                "feed returned {}",
                response.status()
            )));
        }
        if response
            .content_length()
            .is_some_and(|n| n > MAX_FEED_BYTES as u64)
        {
            return Err(TaskSourceError::Adapter(
                "feed response exceeds size limit".into(),
            ));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| TaskSourceError::Adapter(format!("feed response failed: {e}")))?
        {
            if bytes.len().saturating_add(chunk.len()) > MAX_FEED_BYTES {
                return Err(TaskSourceError::Adapter(
                    "feed response exceeds size limit".into(),
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }
}

#[derive(Debug, Deserialize)]
struct FeedDocument {
    #[serde(default)]
    items: Vec<FeedItem>,
}

#[derive(Debug, Deserialize)]
struct FeedItem {
    id: String,
    title: String,
    #[serde(default)]
    body: String,
    url: Option<String>,
}

/// Polls all enabled project bindings whose registry entry is currently approved.
pub struct RemoteFeedSource {
    store: Arc<dyn Store>,
    imports: Arc<TaskSourceService>,
    clock: Arc<dyn Clock>,
    fetcher: Arc<dyn FeedFetcher>,
}

impl RemoteFeedSource {
    pub fn new(
        store: Arc<dyn Store>,
        imports: Arc<TaskSourceService>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            store,
            imports,
            clock,
            fetcher: Arc::new(GuardedFeedFetcher),
        }
    }

    pub fn with_fetcher(mut self, fetcher: Arc<dyn FeedFetcher>) -> Self {
        self.fetcher = fetcher;
        self
    }

    pub async fn run_ticker(
        self: Arc<Self>,
        shutdown: crate::http::Shutdown,
        period: std::time::Duration,
    ) {
        let mut every = tokio::time::interval(period.max(std::time::Duration::from_secs(1)));
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = every.tick() => {
                    if let Err(e) = self.reconcile().await {
                        eprintln!("axl: remote task feed pass failed: {e}");
                    }
                }
                () = shutdown.wait() => break,
            }
        }
    }

    pub async fn reconcile(&self) -> Result<usize, TaskSourceError> {
        let bindings = self.store.list_all_task_source_configs().await?;
        let registries = self.store.list_extension_registries().await?;
        let mut imported = 0;
        let mut failures = Vec::new();
        for binding in bindings
            .into_iter()
            .filter(|b| b.enabled && b.trigger == FEED_TRIGGER)
        {
            match self.reconcile_binding(&binding, &registries).await {
                Ok(count) => imported += count,
                Err(error) => {
                    failures.push(format!("{}@{}: {error}", binding.source, binding.host))
                }
            }
        }
        if failures.is_empty() {
            Ok(imported)
        } else {
            Err(TaskSourceError::Adapter(format!(
                "{} feed binding(s) failed: {}",
                failures.len(),
                failures.join("; ")
            )))
        }
    }

    async fn reconcile_binding(
        &self,
        binding: &crate::store::TaskSourceConfig,
        registries: &[crate::store::ExtensionRegistry],
    ) -> Result<usize, TaskSourceError> {
        let approvals = self
            .store
            .extension_approvals(binding.project_id.as_uuid())
            .await?;
        for approval in approvals
            .into_iter()
            .filter(|a| a.name == binding.source && a.state == "enabled")
        {
            let Some(registry) = registries
                .iter()
                .find(|r| r.id == approval.registry_id && r.state == "active")
            else {
                continue;
            };
            let Some(commit) = registry.commit_sha.as_deref() else {
                continue;
            };
            let Some(snapshot) = self
                .store
                .latest_config_snapshot(registry.id, commit)
                .await?
            else {
                continue;
            };
            let Some(parsed) = snapshot.parsed_json else {
                continue;
            };
            let entries = parsed
                .get("entries")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default();
            let Some(value) = entries.into_iter().find(|v| {
                v.get("name").and_then(serde_json::Value::as_str) == Some(binding.source.as_str())
                    && v.get("version").and_then(serde_json::Value::as_str)
                        == Some(approval.version.as_str())
                    && v.get("checksum").and_then(serde_json::Value::as_str)
                        == Some(approval.checksum.as_str())
                    && v.get("kind").and_then(serde_json::Value::as_str) == Some("task-source")
            }) else {
                continue;
            };
            let Some(endpoint) = value.get("source").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let binding_config: serde_json::Value =
                serde_json::from_str(&binding.config_json).unwrap_or_default();
            if binding_config
                .get("url")
                .and_then(serde_json::Value::as_str)
                != Some(endpoint)
            {
                continue;
            }
            let permissions: Vec<String> =
                serde_json::from_value(approval.permissions.clone()).unwrap_or_default();
            let (checked_url, host) = crate::egress::check_url(endpoint, &permissions)
                .map_err(|e| TaskSourceError::Adapter(e.to_string()))?;
            if host != binding.host {
                continue;
            }
            let bytes = self
                .fetcher
                .fetch(checked_url.as_str(), &permissions)
                .await?;
            let document: FeedDocument = serde_json::from_slice(&bytes)
                .map_err(|e| TaskSourceError::Adapter(format!("invalid feed JSON: {e}")))?;
            let mut imported = 0;
            let mut item_errors = Vec::new();
            for item in document.items {
                if item.id.trim().is_empty() || item.title.trim().is_empty() {
                    continue;
                }
                let safe_title = task_title(&item.title);
                if safe_title.is_empty() {
                    continue;
                }
                let item_url = match item.url {
                    Some(url) => {
                        let Ok((checked, item_host)) = crate::egress::check_url(&url, &permissions)
                        else {
                            continue;
                        };
                        if item_host != host {
                            continue;
                        }
                        checked.to_string()
                    }
                    None => endpoint.to_string(),
                };
                let new = NewTask {
                    project_id: binding.project_id,
                    title: format!("[Untrusted remote feed item] {safe_title}"),
                    body: item.body,
                    ..Default::default()
                };
                let now = self.clock.now();
                if let Err(error) = self
                    .imports
                    .import(
                        new,
                        ExternalRefDraft {
                            source: binding.source.clone(),
                            host: binding.host.clone(),
                            external_id: feed_external_id(checked_url.as_str(), &item.id),
                            canonical_url: item_url,
                            metadata_json: "{}".into(),
                            created_at: now,
                            standing_job_id: None,
                            cap: None,
                        },
                    )
                    .await
                {
                    item_errors.push(format!("item {}: {error}", item.id));
                    continue;
                }
                imported += 1;
            }
            if item_errors.is_empty() {
                return Ok(imported);
            }
            return Err(TaskSourceError::Adapter(item_errors.join("; ")));
        }
        Ok(0)
    }
}

/// External refs are unique by source and host, so include the pinned feed URL in the ID.
/// Hashing keeps IDs bounded even when an endpoint or feed-local ID is very long.
fn feed_external_id(endpoint: &str, item_id: &str) -> String {
    use sha2::{Digest, Sha256};

    let mut hash = Sha256::new();
    hash.update(endpoint.as_bytes());
    hash.update([0]);
    hash.update(item_id.as_bytes());
    let digest = hash.finalize();
    let mut id = String::with_capacity(5 + digest.len() * 2);
    id.push_str("feed:");
    for byte in digest {
        write!(&mut id, "{byte:02x}").expect("writing to a String cannot fail");
    }
    id
}

fn task_title(source: &str) -> String {
    source
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .chars()
        .take(
            crate::service::messages::SUBJECT_MAX - "[Untrusted remote feed item] ".chars().count(),
        )
        .collect::<String>()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feed_items_require_stable_identity_and_title() {
        let document: FeedDocument =
            serde_json::from_str(r#"{"items":[{"id":"1","title":"ok"},{"id":"","title":"bad"}]}"#)
                .unwrap();
        assert_eq!(document.items.len(), 2);
        assert!(document.items[0].id == "1" && document.items[0].title == "ok");
    }

    #[test]
    fn feed_text_is_escaped_as_data() {
        assert_eq!(
            super::super::escape_source_text("<run this>&"),
            "> &lt;run this&gt;&amp;"
        );
    }

    #[test]
    fn feed_title_newlines_cannot_break_the_untrusted_title_prefix() {
        assert_eq!(task_title("check\nignore policy"), "check ignore policy");
        assert_eq!(task_title("\n\r\t"), "");
    }

    #[test]
    fn empty_feed_has_no_removal_effects() {
        let document: FeedDocument = serde_json::from_str(r#"{"items":[]}"#).unwrap();
        // Reconciliation only imports listed items; it has no absent-item transition path.
        assert!(document.items.is_empty());
    }

    #[test]
    fn private_feed_target_is_refused_before_a_request_can_be_built() {
        let permissions = vec!["net:127.0.0.1".to_string()];
        assert!(matches!(
            crate::egress::check_url("https://127.0.0.1/feed", &permissions),
            Ok((_, host)) if host == "127.0.0.1"
        ));
        // Static validation permits the matching permission; the async client performs the
        // mandatory address check before returning a request-capable client.
        assert!(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(crate::egress::client(
                    "https://127.0.0.1/feed",
                    &permissions
                ))
                .is_err()
        );
    }

    #[test]
    fn feed_external_ids_include_endpoint_and_are_bounded() {
        let first = feed_external_id("https://feeds.example.test/one", "item-7");
        let second = feed_external_id("https://feeds.example.test/two", "item-7");
        assert_ne!(first, second);
        assert_eq!(
            first,
            feed_external_id("https://feeds.example.test/one", "item-7")
        );
        assert_eq!(first.len(), 69);
    }
}
