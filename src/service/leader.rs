//! Runs background work only for the term in which this replica holds the lease.

use std::future::Future;
use std::time::Duration;

use tokio::sync::{Mutex, watch};

use crate::config::{Backend, ServerConfig, ServerRole};
use crate::http::Shutdown;
use crate::store::postgres::leader::LeaderConnection;

const POLL_EVERY: Duration = Duration::from_secs(2);

enum Election {
    Disabled,
    Local,
    Postgres(String),
}

pub struct LeaderLease {
    election: Election,
    term: watch::Sender<Option<Shutdown>>,
    running: Mutex<()>,
}

impl LeaderLease {
    pub(crate) fn new(config: &ServerConfig) -> Self {
        let election = match (&config.role, &config.backend) {
            (ServerRole::Api, _) => Election::Disabled,
            (_, Backend::Sqlite(_)) => Election::Local,
            (_, Backend::Postgres(urls)) => Election::Postgres(urls.url.clone()),
        };
        // SQLite has the lease from construction, including when an embedder drives
        // the loops itself.
        let term = matches!(election, Election::Local).then(Shutdown::new);
        Self {
            election,
            term: watch::Sender::new(term),
            running: Mutex::new(()),
        }
    }

    /// The current term ends on demotion, supervisor cancellation, or shutdown.
    pub(crate) fn current(&self) -> Option<Shutdown> {
        self.term.borrow().clone()
    }

    pub fn is_leader(&self) -> bool {
        self.term.borrow().is_some()
    }

    /// Runs one group of background loops at a time. Losing the session drops that
    /// group's futures and ends the term before trying to acquire another.
    pub(crate) async fn run<F, Work>(&self, shutdown: Shutdown, work: F)
    where
        F: Fn() -> Work,
        Work: Future<Output = ()>,
    {
        let Ok(_running) = self.running.try_lock() else {
            return;
        };
        match &self.election {
            Election::Disabled => {}
            Election::Local => {
                let _held = self.mark_leading();
                tokio::select! {
                    biased;
                    () = shutdown.wait() => {}
                    () = work() => {}
                }
            }
            Election::Postgres(url) => {
                tokio::select! {
                    biased;
                    () = shutdown.wait() => {}
                    () = self.campaign(url, work) => {}
                }
            }
        }
    }

    async fn campaign<F, Work>(&self, url: &str, work: F)
    where
        F: Fn() -> Work,
        Work: Future<Output = ()>,
    {
        loop {
            if let Err(e) = self.run_session(url, &work).await {
                eprintln!("axl: background leader session: {e}");
            }
            tokio::time::sleep(POLL_EVERY).await;
        }
    }

    async fn run_session<F, Work>(&self, url: &str, work: F) -> sqlx::Result<()>
    where
        F: Fn() -> Work,
        Work: Future<Output = ()>,
    {
        let mut connection = LeaderConnection::connect(url).await?;
        while !connection.try_acquire().await? {
            tokio::time::sleep(POLL_EVERY).await;
        }
        let _held = self.mark_leading();
        eprintln!("axl: acquired background leadership");
        tokio::select! {
            biased;
            result = monitor(&mut connection) => result,
            () = work() => Ok(()),
        }
    }

    fn mark_leading(&self) -> HeldTerm<'_> {
        self.term.send_if_modified(|term| {
            if term.is_some() {
                return false;
            }
            *term = Some(Shutdown::new());
            true
        });
        HeldTerm(&self.term)
    }
}

async fn monitor(connection: &mut LeaderConnection) -> sqlx::Result<()> {
    loop {
        tokio::time::sleep(POLL_EVERY).await;
        connection.ping().await?;
    }
}

/// Ends the term even if the supervisor task is aborted or unwinds.
struct HeldTerm<'a>(&'a watch::Sender<Option<Shutdown>>);

impl Drop for HeldTerm<'_> {
    fn drop(&mut self) {
        if let Some(term) = self.0.send_replace(None) {
            term.trigger();
        }
    }
}
