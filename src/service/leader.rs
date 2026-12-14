//! Runs background work only for the term in which this replica holds the lease.

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::{Mutex, watch};
use tokio::time::Instant;

use crate::config::{Backend, ServerConfig, ServerRole};
use crate::http::Shutdown;
use crate::store::postgres::leader::{IO_TIMEOUT, LeaderConnection};

/// How long one lease query (connect, lock attempt or probe) may take.
pub const LEASE_IO_TIMEOUT: Duration = IO_TIMEOUT;

/// How often the leader probes its session and a follower tries to take the lock: one
/// lease query per interval per replica, six a minute.
pub const POLL_EVERY: Duration = Duration::from_secs(10);
/// The longest a leader runs without a successful probe: it probes every [`POLL_EVERY`]
/// and each probe must answer within [`LEASE_IO_TIMEOUT`] of its due time, or the term
/// ends. A live leader therefore renews well inside this window on every poll.
pub const LEADER_WINDOW: Duration =
    Duration::from_secs(POLL_EVERY.as_secs() + IO_TIMEOUT.as_secs());
/// After taking a lock someone else held, give the previous leader its entire window
/// to notice and stop, plus a margin, while this contender checks its own session.
pub const TAKEOVER_GRACE: Duration = Duration::from_secs(LEADER_WINDOW.as_secs() + 1);
/// How long a replica that finds the lock free on its first attempt after boot checks its
/// session before starting work. Kept short so a fresh start runs its background jobs
/// about five seconds after boot. A first attempt cannot tell a clean start from a takeover:
/// it covers a previous leader that stopped or crashed, but if Postgres ended a live
/// leader's session (a terminated backend, a server restart) within the last
/// [`LEADER_WINDOW`], the two can overlap by up to `LEADER_WINDOW - STARTUP_GRACE` (7 s).
/// A network partition does not free the lock until Postgres notices the dead connection,
/// which takes longer than that window.
pub const STARTUP_GRACE: Duration = Duration::from_secs(5);
/// Worst case from the old session ending to the new leader's work starting: one
/// follower poll to notice the free lock, then the takeover grace.
pub const FAILOVER_MAX: Duration =
    Duration::from_secs(POLL_EVERY.as_secs() + TAKEOVER_GRACE.as_secs());

enum Election {
    Disabled,
    Local,
    Postgres(String),
}

pub struct LeaderLease {
    election: Election,
    term: watch::Sender<Option<Shutdown>>,
    running: Mutex<()>,
    queries: AtomicU64,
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
            queries: AtomicU64::new(0),
        }
    }

    /// The current term ends on demotion, supervisor cancellation, or shutdown.
    pub(crate) fn current(&self) -> Option<Shutdown> {
        self.term.borrow().clone()
    }

    pub fn is_leader(&self) -> bool {
        self.term.borrow().is_some()
    }

    /// Lease queries this replica has sent so far: lock attempts and session probes.
    pub fn queries(&self) -> u64 {
        self.queries.load(Ordering::Relaxed)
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
        let mut booting = true;
        loop {
            if let Err(e) = self.run_session(url, &work, &mut booting).await {
                eprintln!("axl: background leader session: {e}");
            }
            tokio::time::sleep(POLL_EVERY).await;
        }
    }

    /// `booting` is true until this replica's first lock attempt has been answered: only
    /// a lock won on that attempt starts after [`STARTUP_GRACE`]; every other one waits
    /// [`TAKEOVER_GRACE`].
    async fn run_session<F, Work>(&self, url: &str, work: F, booting: &mut bool) -> sqlx::Result<()>
    where
        F: Fn() -> Work,
        Work: Future<Output = ()>,
    {
        let mut connection = LeaderConnection::connect(url).await?;
        let (acquired_at, grace) = loop {
            self.queries.fetch_add(1, Ordering::Relaxed);
            let acquired = connection.try_acquire().await?;
            let first = std::mem::replace(booting, false);
            if acquired {
                let grace = if first { STARTUP_GRACE } else { TAKEOVER_GRACE };
                break (Instant::now(), grace);
            }
            tokio::time::sleep(POLL_EVERY).await;
        };
        tokio::select! {
            biased;
            result = monitor(&mut connection, acquired_at, &self.queries) => result,
            () = async {
                tokio::time::sleep(grace).await;
                let _held = self.mark_leading();
                eprintln!("axl: acquired background leadership");
                work().await;
            } => Ok(()),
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

async fn monitor(
    connection: &mut LeaderConnection,
    mut last_probe: Instant,
    queries: &AtomicU64,
) -> sqlx::Result<()> {
    loop {
        let next_probe = last_probe + POLL_EVERY;
        tokio::time::sleep_until(next_probe).await;
        last_probe = Instant::now();
        queries.fetch_add(1, Ordering::Relaxed);
        connection.ping_before(next_probe + IO_TIMEOUT).await?;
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
