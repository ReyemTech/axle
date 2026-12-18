//! Runs every job, subscriber and server-owned task of a started server in one `JoinSet`:
//! restarts a failed job or subscriber with a backoff, and bounds shutdown.

use std::collections::HashMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt;
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::context::{ScopeContext, ServerContext};
use super::job::{ChildGuard, Children, Job, JobContext, JobSpec, Schedule};
use super::subscriber::{EventSubscriber, Source, SubscriberSpec};
use crate::events::Event;
use crate::http::Shutdown;

/// How long jobs, subscribers and server-owned tasks get to return after shutdown starts
/// before they are aborted.
pub const JOB_DRAIN: Duration = Duration::from_secs(5);
/// The first restart waits this long; each further one doubles it, up to `BACKOFF_MAX`.
pub(crate) const BACKOFF_START: Duration = Duration::from_secs(1);
pub(crate) const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// A job that ran this long before failing starts its backoff over.
pub(crate) const HEALTHY_RESET: Duration = Duration::from_secs(600);

/// What a supervised task is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TaskKind {
    /// A `with_job` job (or a built-in one).
    Job,
    /// A `with_event_subscriber` subscriber (or a built-in one).
    Subscriber,
    /// Work the server owns: the leader campaign, the metrics listener, one-off startup
    /// work. Not restarted.
    Server,
}

impl TaskKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Job => "job",
            Self::Subscriber => "subscriber",
            Self::Server => "task",
        }
    }
}

/// One supervised task, as `Running::tasks` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Supervised {
    pub kind: TaskKind,
    pub name: String,
}

impl std::fmt::Display for Supervised {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.kind.as_str(), self.name)
    }
}

/// What a bounded shutdown did: the tasks that returned in time and those it aborted after
/// `JOB_DRAIN` (`kind:name`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ShutdownReport {
    pub stopped: Vec<String>,
    pub aborted: Vec<String>,
}

pub(crate) struct Supervisor {
    set: JoinSet<()>,
    names: HashMap<tokio::task::Id, Supervised>,
    listing: Vec<Supervised>,
    cancel: Shutdown,
    metrics: Arc<crate::metrics::Metrics>,
}

impl Supervisor {
    pub(crate) fn new(cancel: Shutdown, metrics: Arc<crate::metrics::Metrics>) -> Self {
        Self {
            set: JoinSet::new(),
            names: HashMap::new(),
            listing: Vec::new(),
            cancel,
            metrics,
        }
    }

    pub(crate) fn tasks(&self) -> Vec<Supervised> {
        self.listing.clone()
    }

    fn spawn<F>(&mut self, who: Supervised, work: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let handle = self.set.spawn(work);
        self.names.insert(handle.id(), who.clone());
        self.listing.push(who);
    }

    /// A server-owned task: run once, never restarted.
    pub(crate) fn spawn_server_task<F>(&mut self, name: &str, work: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.spawn(
            Supervised {
                kind: TaskKind::Server,
                name: name.to_string(),
            },
            work,
        );
    }

    /// One instance of `spec` (in `scope`, for a per-scope job).
    pub(crate) fn spawn_job(
        &mut self,
        spec: &JobSpec,
        server: ServerContext,
        scope: Option<ScopeContext>,
    ) {
        let drive = drive_job(
            spec.name,
            spec.schedule,
            spec.job.clone(),
            server,
            scope,
            self.cancel.clone(),
            self.metrics.clone(),
        );
        self.spawn(
            Supervised {
                kind: TaskKind::Job,
                name: spec.name.to_string(),
            },
            drive,
        );
    }

    /// `spec` in `scope`. Subscribes now, so no event published after this call is missed.
    pub(crate) fn spawn_subscriber(&mut self, spec: &SubscriberSpec, scope: ScopeContext) {
        let rx = subscribe(&scope, spec.source);
        let drive = drive_subscriber(
            spec.name,
            spec.source,
            spec.subscriber.clone(),
            scope,
            rx,
            self.cancel.clone(),
            self.metrics.clone(),
        );
        self.spawn(
            Supervised {
                kind: TaskKind::Subscriber,
                name: spec.name.to_string(),
            },
            drive,
        );
    }

    /// Fires the cancel signal, waits at most `JOB_DRAIN` for every task, then aborts the
    /// rest.
    pub(crate) async fn shutdown(mut self) -> ShutdownReport {
        self.cancel.trigger();
        let mut report = ShutdownReport::default();
        let deadline = Instant::now() + JOB_DRAIN;
        loop {
            match tokio::time::timeout_at(deadline, self.set.join_next_with_id()).await {
                Ok(Some(result)) => {
                    let id = match &result {
                        Ok((id, ())) => *id,
                        Err(e) => e.id(),
                    };
                    let who = self.name_of(id);
                    if let Err(e) = result
                        && e.is_panic()
                    {
                        eprintln!("axl: {who}: panicked");
                    }
                    report.stopped.push(who);
                }
                Ok(None) => break,
                Err(_) => {
                    self.set.abort_all();
                    while let Some(result) = self.set.join_next_with_id().await {
                        match result {
                            Ok((id, ())) => report.stopped.push(self.name_of(id)),
                            Err(e) => report.aborted.push(self.name_of(e.id())),
                        }
                    }
                    break;
                }
            }
        }
        for who in &report.aborted {
            eprintln!(
                "axl: {who} did not stop within {}s; aborted",
                JOB_DRAIN.as_secs()
            );
        }
        report
    }

    fn name_of(&self, id: tokio::task::Id) -> String {
        self.names
            .get(&id)
            .map_or_else(|| "unknown task".to_string(), ToString::to_string)
    }
}

fn subscribe(scope: &ScopeContext, source: Source) -> broadcast::Receiver<Event> {
    match source {
        Source::All => scope.state.bus.subscribe(),
        Source::Local => scope.state.bus.subscribe_local(),
    }
}

pub(crate) fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic".to_string())
}

/// One `run` call, its panic caught; its children end with it.
async fn attempt(job: &dyn Job, ctx: JobContext) -> Result<(), String> {
    let _children = ChildGuard(ctx.children.clone());
    match AssertUnwindSafe(job.run(ctx)).catch_unwind().await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(panic) => Err(format!("panicked: {}", panic_message(&*panic))),
    }
}

/// Waits out a restart backoff; `false` when shutdown started meanwhile.
async fn back_off(
    kind: &str,
    name: &str,
    failure: &str,
    started: Instant,
    backoff: &mut Duration,
    cancel: &Shutdown,
    metrics: &crate::metrics::Metrics,
) -> bool {
    if cancel.is_triggered() {
        return false;
    }
    if started.elapsed() >= HEALTHY_RESET {
        *backoff = BACKOFF_START;
    }
    eprintln!(
        "axl: {kind} {name}: {failure}; restarting in {}s",
        backoff.as_secs()
    );
    metrics.job_restart(name);
    let wait = *backoff;
    *backoff = (*backoff * 2).min(BACKOFF_MAX);
    tokio::select! {
        biased;
        () = cancel.wait() => false,
        () = tokio::time::sleep(wait) => true,
    }
}

async fn drive_job(
    name: &'static str,
    schedule: Schedule,
    job: Arc<dyn Job>,
    server: ServerContext,
    scope: Option<ScopeContext>,
    cancel: Shutdown,
    metrics: Arc<crate::metrics::Metrics>,
) {
    let ctx = || JobContext {
        server: server.clone(),
        scope: scope.clone(),
        cancel: cancel.clone(),
        children: Children::default(),
    };
    let mut backoff = BACKOFF_START;
    loop {
        let started = Instant::now();
        let failure = match schedule {
            Schedule::Loop => match attempt(&*job, ctx()).await {
                Ok(()) if cancel.is_triggered() => return,
                Ok(()) => "returned before shutdown".to_string(),
                Err(why) => why,
            },
            Schedule::Every(period) => loop {
                if cancel.is_triggered() {
                    return;
                }
                if let Err(why) = attempt(&*job, ctx()).await {
                    break why;
                }
                // A full period after the run ends, so a slow run never makes the next
                // one start at once.
                tokio::select! {
                    biased;
                    () = cancel.wait() => return,
                    () = tokio::time::sleep(period) => {}
                }
            },
        };
        if !back_off(
            "job",
            name,
            &failure,
            started,
            &mut backoff,
            &cancel,
            &metrics,
        )
        .await
        {
            return;
        }
    }
}

async fn drive_subscriber(
    name: &'static str,
    source: Source,
    subscriber: Arc<dyn EventSubscriber>,
    scope: ScopeContext,
    mut rx: broadcast::Receiver<Event>,
    cancel: Shutdown,
    metrics: Arc<crate::metrics::Metrics>,
) {
    let mut backoff = BACKOFF_START;
    let mut restarted = false;
    loop {
        let started = Instant::now();
        let run = listen(name, &*subscriber, &scope, &mut rx, &cancel, restarted);
        match AssertUnwindSafe(run).catch_unwind().await {
            Ok(()) => return,
            Err(panic) => {
                let failure = format!("panicked: {}", panic_message(&*panic));
                if !back_off(
                    "subscriber",
                    name,
                    &failure,
                    started,
                    &mut backoff,
                    &cancel,
                    &metrics,
                )
                .await
                {
                    return;
                }
                rx = subscribe(&scope, source);
                restarted = true;
            }
        }
    }
}

/// Feeds `rx` to `subscriber` until shutdown or the bus closes. A lag (the receiver's, a
/// relayed `Event::Lagged`, or a restart) calls `resync`.
async fn listen(
    name: &str,
    subscriber: &dyn EventSubscriber,
    scope: &ScopeContext,
    rx: &mut broadcast::Receiver<Event>,
    cancel: &Shutdown,
    resync_first: bool,
) {
    // A failed resync is retried (1 s doubling to 60 s) before any further event, so a
    // transient failure never leaves the subscriber without the state it missed. `false`:
    // shutdown started meanwhile.
    let resync = || async {
        let mut wait = BACKOFF_START;
        loop {
            match subscriber.resync(scope).await {
                Ok(()) => return true,
                Err(e) => eprintln!(
                    "axl: subscriber {name}: resync: {e}; retrying in {}s",
                    wait.as_secs()
                ),
            }
            tokio::select! {
                biased;
                () = cancel.wait() => return false,
                () = tokio::time::sleep(wait) => {}
            }
            wait = (wait * 2).min(BACKOFF_MAX);
        }
    };
    if resync_first && !resync().await {
        return;
    }
    loop {
        let next = tokio::select! {
            next = rx.recv() => next,
            () = cancel.wait() => return,
        };
        match next {
            Ok(Event::Lagged { .. }) | Err(RecvError::Lagged(_)) => {
                if !resync().await {
                    return;
                }
            }
            Ok(event) => {
                if subscriber.wants(&event)
                    && let Err(e) = subscriber.on_event(scope, &event).await
                {
                    eprintln!("axl: subscriber {name}: {e}");
                }
            }
            Err(RecvError::Closed) => return,
        }
    }
}
