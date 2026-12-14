//! `ServerBuilder`: validates every registration, then wires the server's state.

use std::collections::HashSet;
use std::sync::Arc;

use super::builtin;
use super::context::{FixedScopes, ScopeDirectory};
use super::job::{JobSpec, Placement, Schedule};
use super::server::Server;
use super::subscriber::SubscriberSpec;
use crate::clock::{Clock, SystemClock};
use crate::config::ServerConfig;
use crate::domain::ScopeId;
use crate::http::AppState;
use crate::service::lifecycle::LifecyclePolicy;
use crate::store::{Storage, Store, StoreResult};
use crate::usage::prices::PriceTable;

/// Why `build()` refused the registrations. Nothing was started.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum BuildError {
    /// Two registrations (or one and a built-in) share a name.
    #[error("{kind} name {name:?} is already taken")]
    DuplicateName { kind: &'static str, name: String },
    /// A name that is empty or not `[a-z0-9_-]`.
    #[error("{kind} name {name:?} must be non-empty lowercase letters, digits, '-' or '_'")]
    InvalidName { kind: &'static str, name: String },
    /// `Schedule::Every` with a zero period.
    #[error("job {job:?} runs every 0s; give it a period")]
    InvalidSchedule { job: String },
    /// A placement this version cannot run (`Placement::OncePerCluster` until the leader
    /// lease runs registered jobs).
    #[error("job {job:?}: once-per-cluster jobs are not supported yet")]
    PlacementNotSupported { job: String },
    /// `build()` was called outside a Tokio runtime. The event bus starts its outbox relay
    /// when the state is wired, so a server built without one would never hear other
    /// replicas' events.
    #[error("build the server inside a Tokio runtime")]
    NoRuntime,
}

/// Builds the server `axl serve` runs, with an embedder's jobs, subscribers and lifecycle
/// policy. `build()` does no I/O.
pub struct ServerBuilder {
    config: ServerConfig,
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    scope_id: Option<ScopeId>,
    prices: Option<PriceTable>,
    jobs: Vec<JobSpec>,
    subscribers: Vec<SubscriberSpec>,
    policy: Option<Arc<dyn LifecyclePolicy>>,
}

impl ServerBuilder {
    /// A server over one scope's `store` (opened and migrated by the caller).
    pub fn new(config: ServerConfig, store: Arc<dyn Store>) -> Self {
        Self {
            config,
            store,
            clock: Arc::new(SystemClock),
            scope_id: None,
            prices: None,
            jobs: Vec::new(),
            subscribers: Vec::new(),
            policy: None,
        }
    }

    /// A server over `storage`'s only scope, as `axl serve` runs: reads the scope (the
    /// only I/O of building; `StoreError::SeveralScopes` when there is more than one).
    pub async fn for_only_scope(config: ServerConfig, storage: &dyn Storage) -> StoreResult<Self> {
        let store = crate::store::only_store(storage).await?;
        let scope_id = storage.list_scopes(None, 1).await?.first().map(|s| s.id);
        let mut builder = Self::new(config, store);
        builder.scope_id = scope_id;
        Ok(builder)
    }

    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// The id of the scope the store serves.
    pub fn with_scope_id(mut self, scope: ScopeId) -> Self {
        self.scope_id = Some(scope);
        self
    }

    /// Uses `prices` instead of the built-in table.
    pub fn with_prices(mut self, prices: PriceTable) -> Self {
        self.prices = Some(prices);
        self
    }

    /// Runs `job` under the supervisor once the server starts.
    pub fn with_job(mut self, job: JobSpec) -> Self {
        self.jobs.push(job);
        self
    }

    /// Feeds bus events to `subscriber` once the server starts.
    pub fn with_event_subscriber(mut self, subscriber: SubscriberSpec) -> Self {
        self.subscribers.push(subscriber);
        self
    }

    /// Makes every lifecycle decision through `policy` (`BuiltinPolicy` by default).
    pub fn with_lifecycle_policy(mut self, policy: Arc<dyn LifecyclePolicy>) -> Self {
        self.policy = Some(policy);
        self
    }

    /// Validates every registration, then wires the state. Binds nothing and starts no job
    /// or subscriber (`Server::start` does). Call it inside a Tokio runtime: wiring the
    /// state starts the event bus's outbox relay (`BuildError::NoRuntime` otherwise). On
    /// an error nothing was constructed.
    pub fn build(self) -> Result<Server, BuildError> {
        self.validate()?;
        let mut state = AppState::new(self.store, self.clock, self.config);
        if let Some(prices) = self.prices {
            state = state.with_prices(prices);
        }
        if let Some(id) = self.scope_id {
            state = state.with_scope_id(id);
        }
        if let Some(policy) = self.policy {
            state = state.with_lifecycle_policy(policy);
        }
        // The server serves one scope, so every installation of the App is this scope's.
        if let Some(resolver) = &state.credentials {
            resolver.set_binding(crate::delivery::github::resolver::Binding::Auto);
        }
        let directory: Arc<dyn ScopeDirectory> = Arc::new(FixedScopes::new(self.scope_id));
        let mut subscribers = builtin::subscribers();
        subscribers.extend(self.subscribers);
        Ok(Server::new(state, directory, self.jobs, subscribers))
    }

    fn validate(&self) -> Result<(), BuildError> {
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(BuildError::NoRuntime);
        }
        let mut taken: HashSet<&str> = builtin::RESERVED.into_iter().collect();
        let mut claim = |kind: &'static str, name: &'static str| {
            if !valid_name(name) {
                return Err(BuildError::InvalidName {
                    kind,
                    name: name.to_string(),
                });
            }
            if !taken.insert(name) {
                return Err(BuildError::DuplicateName {
                    kind,
                    name: name.to_string(),
                });
            }
            Ok(())
        };
        for job in &self.jobs {
            claim("job", job.name)?;
            if job.placement == Placement::OncePerCluster {
                return Err(BuildError::PlacementNotSupported {
                    job: job.name.to_string(),
                });
            }
            if job.schedule == Schedule::Every(std::time::Duration::ZERO) {
                return Err(BuildError::InvalidSchedule {
                    job: job.name.to_string(),
                });
            }
        }
        for sub in &self.subscribers {
            claim("subscriber", sub.name)?;
        }
        Ok(())
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}
