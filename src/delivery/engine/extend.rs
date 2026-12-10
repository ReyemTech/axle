//! Observer extensions: an embedder's own facts on each PR snapshot. After the forge read and
//! before the snapshot is stored, each registered [`ObserverExtension`] runs for each
//! observed PR (a few at a time, each call bounded by [`EXTENSION_TIMEOUT`]); its value goes
//! in `PrSnapshot::extra` under its key, where rules read it with `PrSnapshot::extra::<T>`
//! and stay pure. A failed or slow extension leaves its key absent and records its error
//! class in `PrSnapshot::extra_errors`; it never fails the observe.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::future::BoxFuture;
use futures_util::stream;
use futures_util::{FutureExt, StreamExt};

use super::model::PrSnapshot;
use crate::delivery::links::RepoRef;

/// How long one `extend` call may take.
pub const EXTENSION_TIMEOUT: Duration = Duration::from_secs(5);
/// Extension calls in flight at once, per observed item.
pub const EXTENSION_CONCURRENCY: usize = 4;

/// Why an extension produced nothing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{class}: {message}")]
pub struct ExtensionError {
    /// A short stable word (`unavailable`, `decode`); stored on the snapshot.
    pub class: String,
    pub message: String,
}

impl ExtensionError {
    pub fn new(class: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            class: class.into(),
            message: message.into(),
        }
    }
}

/// Attaches facts to a PR snapshot. Runs after the forge read, may do I/O, and must not
/// assume it is called once per PR (each read calls it again).
#[async_trait]
pub trait ObserverExtension: Send + Sync {
    /// Where its value goes in `PrSnapshot::extra`; unique among the registered ones.
    fn key(&self) -> &'static str;
    async fn extend(
        &self,
        repo: &RepoRef,
        snapshot: &PrSnapshot,
    ) -> Result<serde_json::Value, ExtensionError>;
}

/// One call's result: the snapshot's index, the key, the value or the error class.
type Outcome = (usize, &'static str, Result<serde_json::Value, String>);

/// The registered extensions, in order.
pub type ObserverExtensions = Vec<Arc<dyn ObserverExtension>>;

/// Runs every extension on every snapshot in `snaps` (at most `EXTENSION_CONCURRENCY`
/// calls at once, each within `timeout`) and stores the results on them. Returns the
/// failures as `(key, class)` for the log.
pub async fn apply(
    extensions: &[Arc<dyn ObserverExtension>],
    snaps: &mut [PrSnapshot],
    timeout: Duration,
) -> Vec<(String, String)> {
    if extensions.is_empty() || snaps.is_empty() {
        return Vec::new();
    }
    // One extension per key: a later one with a key already taken is left out, so two
    // extensions never overwrite each other's facts.
    let mut keys = std::collections::HashSet::new();
    let extensions: Vec<&Arc<dyn ObserverExtension>> =
        extensions.iter().filter(|e| keys.insert(e.key())).collect();
    // Each call owns what it reads, so the calls can run concurrently and be `Send`.
    let shared: Vec<Arc<PrSnapshot>> = snaps.iter().cloned().map(Arc::new).collect();
    let jobs: Vec<(usize, Arc<dyn ObserverExtension>, Arc<PrSnapshot>)> = shared
        .iter()
        .enumerate()
        .flat_map(|(i, s)| extensions.iter().map(move |e| (i, (*e).clone(), s.clone())))
        .collect();
    let calls: Vec<BoxFuture<'static, Outcome>> = jobs
        .into_iter()
        .map(|(i, ext, s)| {
            async move {
                let key = ext.key();
                let out = match RepoRef::parse(&s.repo.path) {
                    None => Err("repo".to_string()),
                    Some(repo) => {
                        match tokio::time::timeout(timeout, ext.extend(&repo, &s)).await {
                            Ok(Ok(v)) => Ok(v),
                            Ok(Err(e)) => Err(e.class),
                            Err(_) => Err("timeout".to_string()),
                        }
                    }
                };
                (i, key, out)
            }
            .boxed()
        })
        .collect();
    let results: Vec<Outcome> = stream::iter(calls)
        .buffer_unordered(EXTENSION_CONCURRENCY)
        .collect()
        .await;
    let mut failed = Vec::new();
    for (i, key, out) in results {
        let s = &mut snaps[i];
        match out {
            Ok(v) => {
                s.extra.insert(key.to_string(), v);
                s.extra_errors.remove(key);
            }
            Err(class) => {
                s.extra.remove(key);
                s.extra_errors.insert(key.to_string(), class.clone());
                failed.push((key.to_string(), class));
            }
        }
    }
    failed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::engine::review::tests::snapshot;

    struct Fixed(&'static str, i64);

    #[async_trait]
    impl ObserverExtension for Fixed {
        fn key(&self) -> &'static str {
            self.0
        }
        async fn extend(
            &self,
            _: &RepoRef,
            _: &PrSnapshot,
        ) -> Result<serde_json::Value, ExtensionError> {
            Ok(serde_json::json!(self.1))
        }
    }

    #[tokio::test]
    async fn duplicate_key_keeps_the_first() {
        let exts: ObserverExtensions = vec![Arc::new(Fixed("a", 1)), Arc::new(Fixed("a", 2))];
        let mut snaps = vec![snapshot("aaaaaaaa1"), snapshot("bbbbbbbb2")];
        let failed = apply(&exts, &mut snaps, EXTENSION_TIMEOUT).await;
        assert!(failed.is_empty());
        for s in &snaps {
            assert_eq!(s.extra["a"], serde_json::json!(1));
        }
    }
}
