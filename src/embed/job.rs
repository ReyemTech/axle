//! Background jobs (`ServerBuilder::with_job`).

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::task::JoinSet;

use super::context::{ScopeContext, ServerContext};
use crate::http::Shutdown;

/// A job's failure: logged with the job's name, then the job is restarted after a backoff.
pub type JobError = Box<dyn std::error::Error + Send + Sync>;

/// Where a job runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Placement {
    /// On every replica (every process that starts the server).
    EveryReplica,
    /// On every process that runs background work: `--role worker`, and `--role all`
    /// (whose supervisor runs it in the worker child). Never on a `web` process. Not
    /// leader-elected: with several worker replicas each runs it, so a job that must run
    /// once guards its work in the store (a claim, a lock, an idempotent write).
    Workers,
    /// Once in the cluster, on the replica that holds the leader lease. Not supported yet:
    /// `build()` refuses it (`BuildError::PlacementNotSupported`).
    OncePerCluster,
}

/// How many instances of a job run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Per {
    /// One for the server (`JobContext::scope` is `None`).
    Server,
    /// One per served scope (`JobContext::scope` is that scope).
    Scope,
}

/// When a job runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Schedule {
    /// `run` at start, then again a full period after each run ends (so a slow run never
    /// makes the next one start at once).
    Every(Duration),
    /// `run` once; the job owns its timing and returns when `JobContext::cancel` fires. A
    /// return before that counts as a failure and the job is restarted.
    Loop,
}

/// A job's work.
#[async_trait::async_trait]
pub trait Job: Send + Sync {
    async fn run(&self, ctx: JobContext) -> Result<(), JobError>;
}

/// One job registration.
#[derive(Clone)]
pub struct JobSpec {
    /// Unique among jobs and subscribers: `[a-z0-9_-]`, used in logs and as the
    /// `axl_job_restarts_total{job}` label.
    pub name: &'static str,
    pub placement: Placement,
    pub per: Per,
    pub schedule: Schedule,
    pub job: Arc<dyn Job>,
}

impl JobSpec {
    /// An every-replica, per-server job that runs every `period`.
    pub fn every(name: &'static str, period: Duration, job: Arc<dyn Job>) -> Self {
        Self {
            name,
            placement: Placement::EveryReplica,
            per: Per::Server,
            schedule: Schedule::Every(period),
            job,
        }
    }

    /// An every-replica, per-server job that runs until cancelled.
    pub fn looping(name: &'static str, job: Arc<dyn Job>) -> Self {
        Self {
            name,
            placement: Placement::EveryReplica,
            per: Per::Server,
            schedule: Schedule::Loop,
            job,
        }
    }

    /// Runs only where background work runs ([`Placement::Workers`]): the seam for a
    /// periodic job a `web` process must not start.
    pub fn on_workers(mut self) -> Self {
        self.placement = Placement::Workers;
        self
    }

    /// One instance per served scope instead of one for the server.
    pub fn per_scope(mut self) -> Self {
        self.per = Per::Scope;
        self
    }
}

/// What one run of a job gets.
#[derive(Clone)]
pub struct JobContext {
    pub server: ServerContext,
    /// The scope this instance runs in (`Per::Scope`), else `None`.
    pub scope: Option<ScopeContext>,
    /// Fires when the server shuts down.
    pub cancel: Shutdown,
    pub(crate) children: Children,
}

impl JobContext {
    /// Runs `work` beside this run, supervised with it: it is aborted when the `run` call
    /// that spawned it returns, or when the job is cancelled or aborted. Jobs never
    /// `tokio::spawn` detached work.
    pub fn spawn_child<F>(&self, work: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.children.spawn(work);
    }
}

/// The child tasks of one `run` call.
#[derive(Clone, Default)]
pub(crate) struct Children(Arc<Mutex<JoinSet<()>>>);

impl Children {
    fn spawn<F>(&self, work: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut set = self.0.lock().unwrap_or_else(|e| e.into_inner());
        // Reap finished children so a long run does not accumulate them.
        while set.try_join_next().is_some() {}
        set.spawn(work);
    }

    pub(crate) fn abort_all(&self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).abort_all();
    }
}

/// Aborts a run's children when the run ends, however it ends (return, panic, abort).
pub(crate) struct ChildGuard(pub(crate) Children);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.0.abort_all();
    }
}
