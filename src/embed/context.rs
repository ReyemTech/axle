//! The narrow handles extensions get instead of `AppState`.

use std::sync::Arc;

use crate::clock::Clock;
use crate::config::ServerConfig;
use crate::domain::{ProjectId, ScopeId};
use crate::events::Event;
use crate::http::AppState;
use crate::settings::Effective;
use crate::store::{Store, StoreError};

/// Which scopes this process serves.
pub trait ScopeDirectory: Send + Sync {
    /// The scopes served now.
    fn active(&self) -> Vec<ScopeId>;
}

/// A fixed set of scopes: what `axl serve` uses (its storage's only scope).
#[derive(Debug, Clone, Default)]
pub struct FixedScopes(Vec<ScopeId>);

impl FixedScopes {
    pub fn new(scopes: impl IntoIterator<Item = ScopeId>) -> Self {
        Self(scopes.into_iter().collect())
    }
}

impl ScopeDirectory for FixedScopes {
    fn active(&self) -> Vec<ScopeId> {
        self.0.clone()
    }
}

/// What every job and subscriber can read about the server.
#[derive(Clone)]
pub struct ServerContext {
    pub(crate) config: Arc<ServerConfig>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) metrics: Arc<crate::metrics::Metrics>,
    pub(crate) directory: Arc<dyn ScopeDirectory>,
    pub(crate) scopes: Arc<Vec<ScopeContext>>,
}

impl ServerContext {
    pub(crate) fn new(directory: Arc<dyn ScopeDirectory>, scopes: Vec<ScopeContext>) -> Self {
        let first = &scopes[0].state;
        Self {
            config: first.config.clone(),
            clock: first.clock.clone(),
            metrics: first.metrics.clone(),
            directory,
            scopes: Arc::new(scopes),
        }
    }

    /// The server's configuration (read-only).
    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    /// The Prometheus metrics this server serves on `AXL_METRICS_BIND`.
    pub fn metrics(&self) -> &Arc<crate::metrics::Metrics> {
        &self.metrics
    }

    /// Which scopes this process serves.
    pub fn directory(&self) -> &Arc<dyn ScopeDirectory> {
        &self.directory
    }

    /// Every scope this server holds a state for.
    pub fn scopes(&self) -> &[ScopeContext] {
        &self.scopes
    }

    /// The scope `id`, when this server serves it.
    pub fn scope(&self, id: ScopeId) -> Option<ScopeContext> {
        self.scopes.iter().find(|s| s.id() == Some(id)).cloned()
    }
}

/// One scope's services, for a job or subscriber that acts in it.
#[derive(Clone)]
pub struct ScopeContext {
    pub(crate) state: AppState,
}

impl ScopeContext {
    pub(crate) fn new(state: AppState) -> Self {
        Self { state }
    }

    /// The scope's id; `None` when the embedder did not name it (a single-scope server
    /// built without `ServerBuilder::with_scope_id`).
    pub fn id(&self) -> Option<ScopeId> {
        self.state.scope_id
    }

    pub fn tasks(&self) -> &Arc<crate::service::tasks::TaskService> {
        &self.state.tasks
    }

    pub fn messages(&self) -> &Arc<crate::service::messages::MessageService> {
        &self.state.messages
    }

    pub fn delivery(&self) -> &Arc<crate::service::delivery::DeliveryService> {
        &self.state.delivery
    }

    pub fn wake(&self) -> &Arc<crate::service::wake::WakeService> {
        &self.state.wake
    }

    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.state.clock
    }

    /// The delivery engine's capabilities in this scope: what `/v1/engine/*` serves.
    pub fn engine(&self) -> crate::service::engine_api::EngineApi {
        self.state.engine_api()
    }

    /// The effective settings of `project` (or the scope's defaults).
    pub async fn settings(&self, project: Option<ProjectId>) -> Result<Effective, StoreError> {
        crate::service::settings::effective(&*self.state.store, project).await
    }

    /// Publishes `event` on the scope's bus (written to the outbox first, as every core
    /// event is).
    pub async fn publish(&self, event: Event) -> Result<(), StoreError> {
        self.state.bus.publish(event).await
    }

    /// The scope's store. **Unstable:** the `Store` trait changes often and is outside the
    /// embedding compatibility promise; prefer the services.
    pub fn store(&self) -> &Arc<dyn Store> {
        &self.state.store
    }
}
