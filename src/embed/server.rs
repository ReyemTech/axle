//! `Server` (built, not started) and `Running` (its supervised work).

use std::future::Future;
use std::sync::Arc;

use super::builtin;
use super::context::{ScopeContext, ScopeDirectory, ServerContext};
use super::job::{JobSpec, Per};
use super::routes::Mount;
use super::subscriber::SubscriberSpec;
use super::supervisor::{ShutdownReport, Supervised, Supervisor};
use crate::http::AppState;

/// Why `Server::start` refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum StartError {
    #[error("the server was already started")]
    AlreadyStarted,
}

/// A built server. It serves requests through `router`; background work needs `start`.
pub struct Server {
    state: AppState,
    directory: Arc<dyn ScopeDirectory>,
    jobs: Vec<JobSpec>,
    subscribers: Vec<SubscriberSpec>,
    routes: Mount,
    metrics_listener: Option<tokio::net::TcpListener>,
    /// Told when `serve` has started and begins accepting (`notify_serving`).
    serving: Option<tokio::sync::oneshot::Sender<()>>,
    /// Whether `start` fills in GitHub credentials from the store: not when the embedder
    /// gave its own (`ServerBuilder::with_github`).
    adopt_credentials: bool,
    started: bool,
}

impl Server {
    pub(crate) fn new(
        state: AppState,
        directory: Arc<dyn ScopeDirectory>,
        jobs: Vec<JobSpec>,
        subscribers: Vec<SubscriberSpec>,
        routes: Mount,
    ) -> Self {
        Self {
            state,
            directory,
            jobs,
            subscribers,
            routes,
            metrics_listener: None,
            serving: None,
            adopt_credentials: true,
            started: false,
        }
    }

    /// Keeps the GitHub credentials the embedder gave: `start` does not adopt stored ones.
    pub(crate) fn keep_given_credentials(mut self) -> Self {
        self.adopt_credentials = false;
        self
    }

    /// The full router (the core's and every `with_routes` group), for an embedder that
    /// owns its listener. Take it after `start`: the start adopts stored GitHub
    /// credentials, which a router taken before does not see.
    pub fn router(&self) -> axum::Router {
        let extensions = self.routes.router(&self.state, self.context());
        crate::http::router_with(self.state.clone(), extensions)
    }

    /// Serves `GET /metrics` on `listener` once started (`AXL_METRICS_BIND` in `axl serve`).
    pub fn with_metrics_listener(mut self, listener: tokio::net::TcpListener) -> Self {
        self.metrics_listener = Some(listener);
        self
    }

    /// Sends on `serving` once `serve` has started and is about to accept on its listener:
    /// `axl serve` then stops the placeholder that answered on the port while the store
    /// migrated (`http::starting`). Dropped unsent when `serve` fails first.
    pub fn notify_serving(mut self, serving: tokio::sync::oneshot::Sender<()>) -> Self {
        self.serving = Some(serving);
        self
    }

    /// The server's context: its config, clock, metrics and scopes.
    pub fn context(&self) -> ServerContext {
        ServerContext::new(
            self.directory.clone(),
            vec![ScopeContext::new(self.state.clone())],
        )
    }

    /// Starts everything, once: adopts stored GitHub credentials (unless the builder was
    /// given its own with `with_github`) and runs the startup
    /// steps (credential and webhook banners, the App installation sync capped at 15 s),
    /// then starts the subscribers, the jobs, the metrics listener and the leader campaign
    /// under one supervisor. Keep the `Running`: dropping it aborts every task.
    pub async fn start(&mut self) -> Result<Running, StartError> {
        if self.started {
            return Err(StartError::AlreadyStarted);
        }
        self.started = true;
        if self.adopt_credentials {
            self.state = self.state.clone().adopt_stored_credentials().await;
        }
        let startup = builtin::startup(&self.state).await;
        let ctx = self.context();
        let mut supervisor =
            Supervisor::new(self.state.shutdown.clone(), self.state.metrics.clone());
        // Every registration is started from here, in one place: a role split (web only,
        // jobs only) filters these lists.
        for spec in &self.subscribers {
            for scope in ctx.scopes() {
                supervisor.spawn_subscriber(spec, scope.clone());
            }
        }
        if let Some(projects) = startup.repositories {
            supervisor.spawn_server_task(
                builtin::GITHUB_REPOSITORIES,
                builtin::reconcile_repositories(projects),
            );
        }
        let background = self.state.config.role.runs_background();
        for spec in startup.jobs.iter().chain(&self.jobs) {
            if spec.placement == super::job::Placement::Workers && !background {
                continue;
            }
            match spec.per {
                Per::Server => supervisor.spawn_job(spec, ctx.clone(), None),
                Per::Scope => {
                    for scope in ctx.scopes() {
                        supervisor.spawn_job(spec, ctx.clone(), Some(scope.clone()));
                    }
                }
            }
        }
        if let Some(listener) = self.metrics_listener.take() {
            let state = self.state.clone();
            supervisor.spawn_server_task(builtin::METRICS, async move {
                if let Err(e) = crate::http::serve_metrics(listener, state).await {
                    eprintln!("axl: metrics listener: {e}");
                }
            });
        }
        supervisor.spawn_server_task(builtin::LEADER, self.state.leader_tasks());
        Ok(Running { supervisor })
    }

    /// `start`, then serves `listener` until `signal` resolves (in-flight requests get
    /// `http::SHUTDOWN_DRAIN`), then shuts the background work down (`Running::shutdown`),
    /// and last writes the webhook health the drained requests buffered.
    pub async fn serve(
        mut self,
        listener: tokio::net::TcpListener,
        signal: impl Future<Output = ()> + Send + 'static,
    ) -> std::io::Result<()> {
        let running = self.start().await.map_err(std::io::Error::other)?;
        if let Some(serving) = self.serving.take() {
            let _ = serving.send(());
        }
        let shutdown = self.state.shutdown.clone();
        let http = {
            let shutdown = shutdown.clone();
            let app = self.router();
            async move {
                let result =
                    crate::http::serve_router(listener, app, shutdown.clone(), signal).await;
                // Also when the listener failed: the background work stops with it.
                shutdown.trigger();
                result
            }
        };
        // The jobs' drain starts when shutdown fires, beside the requests' drain, so a job
        // gets `JOB_DRAIN` from the cancel signal, not after in-flight requests finished.
        let jobs = async move {
            shutdown.wait().await;
            running.shutdown().await
        };
        let (result, _report) = tokio::join!(http, jobs);
        // Requests still draining after the flush job's last write counted their deliveries
        // into the buffers: write those once more, now that the requests have finished.
        for scope in self.context().scopes() {
            let s = &scope.state;
            if let Err(e) = s.webhook_health.flush(&*s.store).await {
                eprintln!("axl: webhook health: {e}");
            }
        }
        result
    }
}

/// A started server's supervised work.
pub struct Running {
    supervisor: Supervisor,
}

impl Running {
    /// Every job, subscriber and server-owned task started, in start order.
    pub fn tasks(&self) -> Vec<Supervised> {
        self.supervisor.tasks()
    }

    /// Fires the server's shutdown, waits at most `JOB_DRAIN`, then aborts what is left.
    pub async fn shutdown(self) -> ShutdownReport {
        self.supervisor.shutdown().await
    }
}
