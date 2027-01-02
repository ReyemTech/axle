//! The embedding API: build the server `axl serve` runs, with your own background jobs,
//! event subscribers, routes, sign-in, MCP tools, delivery engine rules and task lifecycle
//! policy, without copying `serve`.
//!
//! ```no_run
//! # async fn demo(config: axle::config::ServerConfig, storage: std::sync::Arc<dyn axle::store::Storage>)
//! # -> Result<(), Box<dyn std::error::Error>> {
//! use axle::embed::ServerBuilder;
//! let server = ServerBuilder::for_only_scope(config, storage.as_ref()).await?.build()?;
//! let listener = tokio::net::TcpListener::bind("127.0.0.1:7420").await?;
//! server.serve(listener, async { let _ = tokio::signal::ctrl_c().await; }).await?;
//! # Ok(()) }
//! ```
//!
//! Only what this module exports is covered by the embedding compatibility promise;
//! `AppState`, the `Store` trait, `Event` variants and service internals are not. See
//! `docs/embedding.md`.

pub(crate) mod auth;
mod builder;
pub(crate) mod builtin;
mod context;
mod job;
mod routes;
mod server;
mod subscriber;
pub(crate) mod supervisor;
pub(crate) mod tools;

/// The task lifecycle policy (`ServerBuilder::with_lifecycle_policy`) and the fleet policy
/// (`ServerBuilder::with_fleet_policy`).
pub mod policy {
    pub use crate::service::autonomy::rules::{ResumeAction, ResumeInput};
    pub use crate::service::handoff::rules::{ContextInput, Mode as ResetMode};
    pub use crate::service::lifecycle::{
        BuiltinFleetPolicy, BuiltinPolicy, FleetLimits, FleetPolicy, HandoffInput, LifecyclePolicy,
        MAX_LEASE, MIN_LEASE, PlanGateInput, PolicyCtx, ReleaseBy, StallDecision, StallInput,
        TaskDoneInput,
    };
}

pub use auth::{AuthError, Authenticator, CSRF_HEADER, Caller, Credential, Grant, Principal, Role};
pub use builder::{BuildError, ServerBuilder};
pub use context::{FixedScopes, ScopeContext, ScopeDirectory, ServerContext};
pub use job::{Job, JobContext, JobError, JobSpec, Per, Placement, Schedule};
pub use policy::{BuiltinFleetPolicy, BuiltinPolicy, FleetPolicy, LifecyclePolicy};
pub use routes::{ExtRoutes, RESERVED_PREFIXES, RouteAuth, RouteSpec, RouteState};
pub use server::{Running, Server, StartError};
pub use subscriber::{EventSubscriber, Source, SubscriberError, SubscriberSpec};
pub use supervisor::{JOB_DRAIN, ShutdownReport, Supervised, TaskKind};
pub use tools::{ExtTool, ToolContext, ToolError, ToolHandler, ToolOutput, ToolSet};

pub use crate::delivery::engine::extend::ObserverExtension;
pub use crate::delivery::engine::registry::{ActionHandler, RegistryError, Rule};
pub use crate::delivery::github::credentials::GithubCredentials;
pub use crate::http::forge::ForgeScopes;

pub use crate::config::ServerConfig;
pub use crate::domain::{Actor, ProjectId, ScopeId, TaskId, TokenId};
pub use crate::events::Event;
pub use crate::http::Shutdown;
