//! The embedding API (`axle::embed`): `ServerBuilder` validation, the supervisor's jobs and
//! subscribers, the lifecycle policy, and parity with what `axl serve` started before the
//! builder existed.
//!
//! One binary, one module per area; each module starts with `use super::*`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axle::config::ServerConfig;
use axle::embed::{
    BuildError, Event, EventSubscriber, Job, JobContext, JobError, JobSpec, ScopeContext,
    ServerBuilder, Source, SubscriberError, SubscriberSpec,
};
use axle::store::Store;
use axle::store::sqlite::SqliteStore;

mod build;
mod events;
mod github;
mod http;
mod jobs;
mod mcp;
mod parity;
mod policy;

fn config_with(extra: &[(&str, &str)]) -> ServerConfig {
    let extra: Vec<(String, String)> = extra
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    ServerConfig::from_lookup(move |k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => extra
            .iter()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.clone()),
    })
    .unwrap()
}

fn config() -> ServerConfig {
    config_with(&[])
}

async fn store() -> Arc<dyn Store> {
    Arc::new(
        SqliteStore::from_pool(crate::common::sqlite_pool().await)
            .await
            .unwrap(),
    )
}

async fn builder() -> ServerBuilder {
    ServerBuilder::new(config(), store().await)
}

/// A job that counts its runs and then does `then`.
struct Counting {
    runs: Arc<AtomicUsize>,
    then: Then,
}

#[derive(Clone, Copy)]
enum Then {
    /// Return at once.
    Return,
    /// Wait for the cancel signal, then return.
    WaitCancel,
    /// Never return (ignores the cancel signal).
    Hang,
    /// Panic on the first run, return at once after.
    PanicOnce,
}

impl Counting {
    fn new(then: Then) -> (Arc<Self>, Arc<AtomicUsize>) {
        let runs = Arc::new(AtomicUsize::new(0));
        (
            Arc::new(Self {
                runs: runs.clone(),
                then,
            }),
            runs,
        )
    }
}

#[async_trait::async_trait]
impl Job for Counting {
    async fn run(&self, ctx: JobContext) -> Result<(), JobError> {
        let n = self.runs.fetch_add(1, Ordering::SeqCst);
        match self.then {
            Then::Return => {}
            Then::WaitCancel => ctx.cancel.wait().await,
            Then::Hang => std::future::pending::<()>().await,
            Then::PanicOnce => {
                if n == 0 {
                    panic!("first run fails");
                }
            }
        }
        Ok(())
    }
}

/// Waits up to `within` for `cond`.
async fn eventually(within: Duration, cond: impl Fn() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + within;
    while tokio::time::Instant::now() < deadline {
        if cond() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    cond()
}
