//! `ServerBuilder`: validates every registration, then wires the server's state.

use std::collections::HashSet;
use std::sync::Arc;

use super::auth::Authenticator;
use super::builtin;
use super::context::{FixedScopes, ScopeDirectory};
use super::job::{JobSpec, Placement, Schedule};
use super::routes::{Mount, RouteAuth, RouteSpec};
use super::server::Server;
use super::subscriber::SubscriberSpec;
use super::tools::{ExtTool, ExtTools, ToolSet};
use crate::clock::{Clock, SystemClock};
use crate::config::ServerConfig;
use crate::delivery::engine::extend::ObserverExtension;
use crate::delivery::engine::registry::{
    ActionHandler, ActionHandlers, RegistryError, Rule, RuleRegistry,
};
use crate::delivery::github::credentials::GithubCredentials;
use crate::domain::ScopeId;
use crate::http::AppState;
use crate::http::forge::ForgeScopes;
use crate::service::lifecycle::{FleetPolicy, LifecyclePolicy};
use crate::store::{Storage, Store, StoreResult};
use crate::usage::prices::PriceTable;

/// Why `build()` refused the registrations. Nothing was started.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum BuildError {
    /// Two registrations (or one and a built-in) share a name.
    #[error("{kind} name {name:?} is already taken")]
    DuplicateName { kind: &'static str, name: String },
    /// A name that is empty or not `[a-z0-9_-]` (an engine rule id also allows `.`, up to
    /// 64 bytes).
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
    /// Two extension routes on one method and path, or two paths axum cannot tell apart
    /// (`/a/{id}` and `/a/{name}`). `with` names the other route and its group.
    #[error("route {method} {path} conflicts with {with}")]
    RouteConflict {
        method: String,
        path: String,
        with: String,
    },
    /// An extension path at or under a path the core serves (`routes::RESERVED_PREFIXES`).
    #[error("{path:?} is reserved for the core")]
    ReservedPath { path: String },
    /// A prefix that is not a static path, or a route path that is not `/…`.
    #[error("{path:?}: {reason}")]
    InvalidPath { path: String, reason: &'static str },
    /// `RouteAuth::Principal` or `Bearer` routes on a server that does not know its scope's
    /// id (`ServerBuilder::new` without `with_scope_id`): no caller could be admitted to it.
    #[error("routes {routes:?} need the server's scope id: use for_only_scope or with_scope_id")]
    ScopeRequired { routes: String },
    /// An MCP tool named like a core tool or another extension tool.
    #[error("MCP tool {name:?} is already served")]
    ToolConflict { name: String },
    /// An MCP tool whose input schema does not describe an object (`"type": "object"`).
    #[error("MCP tool {name:?}: the input schema must be a JSON object")]
    InvalidToolSchema { name: String },
    /// A delivery engine registration the registry refused: a duplicate rule id, a
    /// duplicate handler or a built-in action kind.
    #[error(transparent)]
    Registry(#[from] RegistryError),
}

/// Builds the server `axl serve` runs, with an embedder's jobs, subscribers and lifecycle
/// policy. `build()` does no I/O.
pub struct ServerBuilder {
    config: ServerConfig,
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    scope_id: Option<ScopeId>,
    /// The scope's name, when known (`for_only_scope`): `X-Axl-Scope` may name it.
    scope_name: Option<String>,
    directory: Option<Arc<dyn ScopeDirectory>>,
    prices: Option<PriceTable>,
    jobs: Vec<JobSpec>,
    subscribers: Vec<SubscriberSpec>,
    routes: Vec<RouteSpec>,
    authenticators: Option<Vec<Arc<dyn Authenticator>>>,
    policy: Option<Arc<dyn LifecyclePolicy>>,
    fleet_policy: Option<Arc<dyn FleetPolicy>>,
    tools: Vec<ExtTool>,
    rules: Vec<Arc<dyn Rule>>,
    handlers: Vec<Arc<dyn ActionHandler>>,
    observers: Vec<Arc<dyn ObserverExtension>>,
    forge_scopes: Option<Arc<dyn ForgeScopes>>,
    github: Option<Github>,
}

/// The GitHub credentials `with_github` gives: read, and merge when the scope may merge.
type Github = (
    Arc<dyn GithubCredentials>,
    Option<Arc<dyn GithubCredentials>>,
);

/// What `validate` built from the registrations, for `build` to wire.
struct Checked {
    tools: ExtTools,
    rules: Option<RuleRegistry>,
    handlers: Option<ActionHandlers>,
}

impl ServerBuilder {
    /// A server over one scope's `store` (opened and migrated by the caller).
    pub fn new(config: ServerConfig, store: Arc<dyn Store>) -> Self {
        Self {
            config,
            store,
            clock: Arc::new(SystemClock),
            scope_id: None,
            scope_name: None,
            directory: None,
            prices: None,
            jobs: Vec::new(),
            subscribers: Vec::new(),
            routes: Vec::new(),
            authenticators: None,
            policy: None,
            fleet_policy: None,
            tools: Vec::new(),
            rules: Vec::new(),
            handlers: Vec::new(),
            observers: Vec::new(),
            forge_scopes: None,
            github: None,
        }
    }

    /// A server over `storage`'s only scope, as `axl serve` runs: reads the scope (the
    /// only I/O of building; `StoreError::SeveralScopes` when there is more than one).
    pub async fn for_only_scope(config: ServerConfig, storage: &dyn Storage) -> StoreResult<Self> {
        let store = crate::store::only_store(storage).await?;
        let scope = storage.list_scopes(None, 1).await?.into_iter().next();
        let mut builder = Self::new(config, store);
        builder.scope_id = scope.as_ref().map(|s| s.id);
        builder.scope_name = scope.map(|s| s.name);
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

    /// Which of the server's scopes are active (a fixed list of the one scope by default).
    /// Read on every principal request: a grant for a scope not in `active()` is dropped,
    /// so a host that disables a tenant's scope says so here.
    pub fn with_scopes(mut self, directory: Arc<dyn ScopeDirectory>) -> Self {
        self.directory = Some(directory);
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

    /// Serves `routes` under its prefix, behind its `RouteAuth` and the server's own
    /// layers. Not mounted on a worker (`AXL_ROLE=worker`), as the core API is not.
    pub fn with_routes(mut self, routes: RouteSpec) -> Self {
        self.routes.push(routes);
        self
    }

    /// Signs in `RouteAuth::Principal` requests with `auth` (after any registered before
    /// it; the first that recognises the request wins). The first call replaces the
    /// default sign-in (admin secret or owner grant, agent token, UI session). Whatever
    /// `auth` answers, the core still admits the scope, rate-limits, checks CSRF for
    /// ambient credentials and checks the role.
    pub fn with_auth(mut self, auth: Arc<dyn Authenticator>) -> Self {
        self.authenticators.get_or_insert_with(Vec::new).push(auth);
        self
    }

    /// Makes every lifecycle decision through `policy` (`BuiltinPolicy` by default).
    pub fn with_lifecycle_policy(mut self, policy: Arc<dyn LifecyclePolicy>) -> Self {
        self.policy = Some(policy);
        self
    }

    /// Takes the fleet's tier limits from `policy` (`BuiltinFleetPolicy`, no limits, by
    /// default).
    pub fn with_fleet_policy(mut self, policy: Arc<dyn FleetPolicy>) -> Self {
        self.fleet_policy = Some(policy);
        self
    }

    /// Serves `tools` on `/mcp` after the core tools (and after tools registered before).
    /// A name a core tool or another extension tool has fails `build()`
    /// (`BuildError::ToolConflict`).
    pub fn with_mcp_tools(mut self, tools: ToolSet) -> Self {
        self.tools.extend(tools.tools);
        self
    }

    /// Runs `rule` in the delivery engine after the built-in rules. It only records what it
    /// would do (`shadow`) until the owner sets it to `engine` in `delivery.engine_rules`.
    /// A duplicate id fails `build()` (`BuildError::Registry`), and so does one the setting
    /// cannot name (`BuildError::InvalidName`: lowercase letters, digits, `_`, `.` or `-`, at
    /// most 64 bytes).
    pub fn with_engine_rule(mut self, rule: Arc<dyn Rule>) -> Self {
        self.rules.push(rule);
        self
    }

    /// Performs the engine's custom action kind `handler.kind()`. A built-in or duplicate
    /// kind fails `build()` (`BuildError::Registry`).
    pub fn with_action_handler(mut self, handler: Arc<dyn ActionHandler>) -> Self {
        self.handlers.push(handler);
        self
    }

    /// Runs `extension` on every PR snapshot the engine observes (its facts land in
    /// `PrSnapshot::extra` under its key). A duplicate key fails `build()`.
    pub fn with_observer_extension(mut self, extension: Arc<dyn ObserverExtension>) -> Self {
        self.observers.push(extension);
        self
    }

    /// Hands forge deliveries and install callbacks to the scopes `scopes` names. The
    /// scope's GitHub App installations then bind only through a signed install state, not
    /// automatically as on a one-scope server.
    pub fn with_forge_scopes(mut self, scopes: Arc<dyn ForgeScopes>) -> Self {
        self.forge_scopes = Some(scopes);
        self
    }

    /// Uses `read` (and `merge`, for the Merge PR button and auto-merge) as the scope's
    /// GitHub credentials instead of the ones the configuration gives. They are kept as
    /// given: `Server::start` does not add stored credentials (a `None` merge stays `None`).
    pub fn with_github(
        mut self,
        read: Arc<dyn GithubCredentials>,
        merge: Option<Arc<dyn GithubCredentials>>,
    ) -> Self {
        self.github = Some((read, merge));
        self
    }

    /// Validates every registration, then wires the state. Binds nothing and starts no job
    /// or subscriber (`Server::start` does). Call it inside a Tokio runtime: wiring the
    /// state starts the event bus's outbox relay (`BuildError::NoRuntime` otherwise). On
    /// an error nothing was constructed.
    pub fn build(self) -> Result<Server, BuildError> {
        let checked = self.validate()?;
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
        if let Some(policy) = self.fleet_policy {
            state = state.with_fleet_policy(policy);
        }
        state = state.with_mcp_tools(checked.tools);
        if let Some(rules) = checked.rules {
            state = state.with_engine_rules(rules);
        }
        if let Some(handlers) = checked.handlers {
            state = state.with_action_handlers(handlers);
        }
        if !self.observers.is_empty() {
            state = state.with_observer_extensions(self.observers);
        }
        // Without `forge_scopes` the server serves one scope, so every installation of the
        // App is this scope's. With it, installations bind through the signed install state
        // the router hands to the named scope (the resolver's default).
        let one_scope = self.forge_scopes.is_none();
        let given_github = self.github.is_some();
        if let Some(scopes) = self.forge_scopes {
            state = state.with_forge_scopes(scopes);
        }
        if let Some((read, merge)) = self.github {
            state = state.with_github(read, merge);
        }
        if one_scope && let Some(resolver) = &state.credentials {
            resolver.set_binding(crate::delivery::github::resolver::Binding::Auto);
        }
        let directory: Arc<dyn ScopeDirectory> = self
            .directory
            .unwrap_or_else(|| Arc::new(FixedScopes::new(self.scope_id)));
        let mut subscribers = builtin::subscribers();
        subscribers.extend(self.subscribers);
        let names = self.scope_id.zip(self.scope_name).into_iter().collect();
        // The core's `/v1/engine` groups go through the same principal layer as extensions'.
        let mut routes = crate::http::engine::route_specs();
        routes.extend(self.routes);
        let mount = Mount::new(routes, self.authenticators, &state.config, names);
        let server = Server::new(state, directory, self.jobs, subscribers, mount);
        Ok(if given_github {
            server.keep_given_credentials()
        } else {
            server
        })
    }

    fn validate(&self) -> Result<Checked, BuildError> {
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
        let tools = self.check_tools()?;
        let rules = if self.rules.is_empty() {
            None
        } else {
            let mut rules = RuleRegistry::builtin();
            for rule in &self.rules {
                // An id `delivery.engine_rules` cannot name could never be set to `engine`.
                if !crate::settings::rule_id_ok(rule.id()) {
                    return Err(BuildError::InvalidName {
                        kind: "engine rule",
                        name: rule.id().to_string(),
                    });
                }
                rules.register(rule.clone())?;
            }
            Some(rules)
        };
        let handlers = if self.handlers.is_empty() {
            None
        } else {
            let mut handlers = ActionHandlers::new();
            for handler in &self.handlers {
                handlers.register(handler.clone())?;
            }
            Some(handlers)
        };
        // The registry's fact observer holds its key.
        let mut keys = HashSet::from([crate::service::registry::remote::FACTS_KEY]);
        for ext in &self.observers {
            if !keys.insert(ext.key()) {
                return Err(BuildError::DuplicateName {
                    kind: "observer extension",
                    name: ext.key().to_string(),
                });
            }
        }
        super::routes::validate(&self.routes)?;
        if self.scope_id.is_none() {
            let principal: Vec<&str> = self
                .routes
                .iter()
                .filter(|r| !matches!(r.auth, RouteAuth::Public))
                .map(|r| r.name)
                .collect();
            if !principal.is_empty() {
                return Err(BuildError::ScopeRequired {
                    routes: principal.join(", "),
                });
            }
        }
        Ok(Checked {
            tools,
            rules,
            handlers,
        })
    }

    /// The extension tools, checked: valid names, none a core tool's or another's, object
    /// schemas.
    fn check_tools(&self) -> Result<ExtTools, BuildError> {
        let core: HashSet<String> = crate::mcp::AxleMcp::tool_definitions()
            .into_iter()
            .map(|t| t.name.into_owned())
            .collect();
        let mut seen = HashSet::new();
        for tool in &self.tools {
            if !valid_name(&tool.name) {
                return Err(BuildError::InvalidName {
                    kind: "MCP tool",
                    name: tool.name.clone(),
                });
            }
            if core.contains(&tool.name) || !seen.insert(tool.name.as_str()) {
                return Err(BuildError::ToolConflict {
                    name: tool.name.clone(),
                });
            }
            if tool.input_schema.get("type").and_then(|t| t.as_str()) != Some("object") {
                return Err(BuildError::InvalidToolSchema {
                    name: tool.name.clone(),
                });
            }
        }
        Ok(ExtTools::new(self.tools.clone()))
    }
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}
