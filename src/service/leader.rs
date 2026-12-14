//! Runs background work only for the term in which this replica holds the lease.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use time::OffsetDateTime;
use tokio::sync::{Mutex, watch};
use tokio::time::Instant;

use crate::clock::Clock;
use crate::config::{Backend, ServerConfig, ServerRole};
use crate::http::Shutdown;
use crate::store::Store;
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
/// How long a leader's heartbeat write may take before its session probe is sent: half the
/// probe's I/O budget, so a slow store cannot use up the probe's own time. A write that
/// misses it ends the term.
const BEAT_TIMEOUT: Duration = Duration::from_secs(IO_TIMEOUT.as_secs() / 2);
/// The shortest a replica that finds the lock free on its first attempt after boot checks
/// its session before starting work, so a clean start runs its background jobs about five
/// seconds after boot. A first attempt cannot tell a clean start from a takeover by the lock
/// alone, so it also reads the leader heartbeat (see [`startup_grace`]): when a leader
/// confirmed its session within the last [`LEADER_WINDOW`], it may still be running, and the
/// new replica waits until that window has passed.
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

/// How long a replica that won the lock on its first attempt after boot waits before
/// starting work, given the stored leader heartbeat and the time it won the lock.
///
/// A leader stamps the heartbeat just before each successful session probe, and its term
/// ends at most [`LEADER_WINDOW`] after that probe. So when the heartbeat is younger than the
/// window, the previous leader may still be running: wait the rest of its window, and never
/// less than [`STARTUP_GRACE`]. With no heartbeat, or a stale one, wait [`STARTUP_GRACE`].
/// A heartbeat stamped in the future (clock skew between replicas) waits the whole window.
/// The age compares two replicas' clocks, so it assumes they are synchronised (NTP).
pub fn startup_grace(heartbeat: Option<OffsetDateTime>, now: OffsetDateTime) -> Duration {
    let Some(beat_at) = heartbeat else {
        return STARTUP_GRACE;
    };
    let age = Duration::try_from(now - beat_at).unwrap_or(Duration::ZERO);
    LEADER_WINDOW.saturating_sub(age).max(STARTUP_GRACE)
}

pub struct LeaderLease {
    election: Election,
    term: watch::Sender<Option<Shutdown>>,
    running: Mutex<()>,
    queries: AtomicU64,
    /// Where the leader heartbeat is written and read, and the clock that stamps it.
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    /// This replica's id in the leader heartbeat, random per process.
    holder: String,
}

impl LeaderLease {
    pub(crate) fn new(config: &ServerConfig, store: Arc<dyn Store>, clock: Arc<dyn Clock>) -> Self {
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
            store,
            clock,
            holder: uuid::Uuid::now_v7().to_string(),
        }
    }

    /// This replica's id in the leader heartbeat.
    pub fn holder(&self) -> &str {
        &self.holder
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
    /// a lock won on that attempt may start after [`STARTUP_GRACE`] (see [`startup_grace`]);
    /// every other one waits [`TAKEOVER_GRACE`].
    async fn run_session<F, Work>(&self, url: &str, work: F, booting: &mut bool) -> sqlx::Result<()>
    where
        F: Fn() -> Work,
        Work: Future<Output = ()>,
    {
        let mut connection = LeaderConnection::connect(url).await?;
        let (acquired_at, beat_at, first) = loop {
            self.queries.fetch_add(1, Ordering::Relaxed);
            let (sent, beat_at) = (Instant::now(), self.clock.now());
            let acquired = connection.try_acquire().await?;
            let first = std::mem::replace(booting, false);
            if acquired {
                break (sent, beat_at, first);
            }
            tokio::time::sleep(POLL_EVERY).await;
        };
        let grace = if first {
            // Read the previous leader's heartbeat before this replica stamps its own.
            match tokio::time::timeout(IO_TIMEOUT, self.store.leader_heartbeat()).await {
                Ok(Ok(heartbeat)) => startup_grace(heartbeat.map(|h| h.beat_at), beat_at),
                Ok(Err(e)) => {
                    eprintln!("axl: reading the leader heartbeat: {e}; waiting the takeover grace");
                    TAKEOVER_GRACE
                }
                Err(_) => {
                    eprintln!(
                        "axl: reading the leader heartbeat timed out; waiting the takeover grace"
                    );
                    TAKEOVER_GRACE
                }
            }
        } else {
            TAKEOVER_GRACE
        };
        // Stamped before work can start, so a replica booting after this one's session ends
        // waits out this term's window too.
        self.beat(beat_at, Instant::now() + IO_TIMEOUT).await?;
        tokio::select! {
            biased;
            result = monitor(&mut connection, acquired_at, self) => result,
            () = async {
                tokio::time::sleep_until(acquired_at + grace).await;
                let _held = self.mark_leading();
                eprintln!("axl: acquired background leadership");
                work().await;
            } => Ok(()),
        }
    }

    /// Records that this replica holds the lock and may lead until one [`LEADER_WINDOW`]
    /// after `beat_at`, giving up at `deadline`. A failed or late write is an error that ends
    /// the session: a term never starts or renews unless its heartbeat is stored, or a
    /// replica booting after this session ends could read an older stamp and start early.
    async fn beat(&self, beat_at: OffsetDateTime, deadline: Instant) -> sqlx::Result<()> {
        let failed = |why: String| {
            sqlx::Error::Io(std::io::Error::other(format!(
                "writing the leader heartbeat: {why}"
            )))
        };
        match tokio::time::timeout_at(
            deadline,
            self.store.write_leader_heartbeat(&self.holder, beat_at),
        )
        .await
        {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(failed(e.to_string())),
            Err(_) => Err(failed("timed out".into())),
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
    lease: &LeaderLease,
) -> sqlx::Result<()> {
    loop {
        let next_probe = last_probe + POLL_EVERY;
        tokio::time::sleep_until(next_probe).await;
        // A successful probe extends the term to one window past this instant, so the
        // heartbeat carries this instant and is stored before the probe can renew: a replica
        // that wins the lock after this session ends never reads an older stamp than the
        // term it could overlap.
        last_probe = Instant::now();
        let beat_at = lease.clock.now();
        lease.beat(beat_at, next_probe + BEAT_TIMEOUT).await?;
        lease.queries.fetch_add(1, Ordering::Relaxed);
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
