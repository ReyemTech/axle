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
pub const POLL_EVERY: Duration = LeaseTiming::PRODUCTION.poll_every;
/// The longest a leader runs without a successful probe: it probes every [`POLL_EVERY`]
/// and each probe must answer within [`LEASE_IO_TIMEOUT`] of its due time, or the term
/// ends. A live leader therefore renews well inside this window on every poll.
pub const LEADER_WINDOW: Duration = LeaseTiming::PRODUCTION.leader_window();
/// After taking a lock someone else held, give the previous leader its entire window
/// to notice and stop, plus a margin, while this contender checks its own session.
pub const TAKEOVER_GRACE: Duration = LeaseTiming::PRODUCTION.takeover_grace();
/// The shortest a replica that finds the lock free on its first attempt after boot checks
/// its session before starting work, so a clean start runs its background jobs about five
/// seconds after boot. A first attempt cannot tell a clean start from a takeover by the lock
/// alone, so it also reads the leader heartbeat (see [`startup_grace`]): when a leader
/// confirmed its session within the last [`LEADER_WINDOW`], it may still be running, and the
/// new replica waits until that window has passed.
pub const STARTUP_GRACE: Duration = LeaseTiming::PRODUCTION.startup_grace;
/// Worst case from the old session ending to the new leader's work starting: one
/// follower poll to notice the free lock, then the takeover grace.
pub const FAILOVER_MAX: Duration = LeaseTiming::PRODUCTION.failover_max();

/// The lease's intervals. Production always runs [`LeaseTiming::PRODUCTION`] (the constants
/// above); tests shorten them through `AppState::with_timing`. The lease query timeout
/// ([`LEASE_IO_TIMEOUT`]) is not shortened: it bounds real round trips to PostgreSQL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeaseTiming {
    /// See [`POLL_EVERY`].
    pub poll_every: Duration,
    /// See [`STARTUP_GRACE`].
    pub startup_grace: Duration,
}

impl LeaseTiming {
    pub const PRODUCTION: Self = Self {
        poll_every: Duration::from_secs(10),
        startup_grace: Duration::from_secs(5),
    };

    /// See [`LEADER_WINDOW`].
    pub const fn leader_window(&self) -> Duration {
        self.poll_every.saturating_add(IO_TIMEOUT)
    }

    /// See [`TAKEOVER_GRACE`].
    pub const fn takeover_grace(&self) -> Duration {
        self.leader_window().saturating_add(Duration::from_secs(1))
    }

    /// See [`FAILOVER_MAX`].
    pub const fn failover_max(&self) -> Duration {
        self.poll_every.saturating_add(self.takeover_grace())
    }

    /// See [`startup_grace`].
    pub fn startup_grace(
        &self,
        heartbeat: Option<OffsetDateTime>,
        acquired_at: OffsetDateTime,
    ) -> Duration {
        let Some(beat_at) = heartbeat else {
            return self.startup_grace;
        };
        let age = Duration::try_from(acquired_at - beat_at).unwrap_or(Duration::ZERO);
        self.leader_window()
            .saturating_sub(age)
            .max(self.startup_grace)
    }
}

impl Default for LeaseTiming {
    fn default() -> Self {
        Self::PRODUCTION
    }
}

enum Election {
    Disabled,
    Local,
    Postgres(String),
}

/// How long a replica that won the lock on its first attempt after boot waits before
/// starting work, given the stored leader heartbeat and the time it won the lock.
///
/// `acquired_at` must be read after the lock attempt has answered, not before it was sent:
/// the previous leader can stamp while the attempt is in transit, and only an instant taken
/// after acquisition is guaranteed to be later than that stamp.
///
/// A leader stamps the heartbeat when it wins the lock and with every session probe (the
/// stamp is the probe's start), and its term ends at most [`LEADER_WINDOW`] after that. So
/// when the heartbeat is younger than the window, the previous leader may still be running:
/// wait the rest of its window, and never less than [`STARTUP_GRACE`]. With no heartbeat, or
/// a stale one, wait [`STARTUP_GRACE`]. A heartbeat stamped later than `acquired_at` (clock
/// skew between replicas) waits the whole window: the previous leader's last successful
/// probe started before its session ended, so before this acquisition, and its term ends
/// within one window of it whatever the clocks say. The age compares two replicas' clocks,
/// so it assumes they are synchronised (NTP).
pub fn startup_grace(heartbeat: Option<OffsetDateTime>, acquired_at: OffsetDateTime) -> Duration {
    LeaseTiming::PRODUCTION.startup_grace(heartbeat, acquired_at)
}

/// When a replica that won the lock on its first attempt after boot may start work: the later
/// of [`STARTUP_GRACE`] after acquisition and the end of the previous leader's window
/// (`beat_at + LEADER_WINDOW`), never more than [`LEADER_WINDOW`] after acquisition (see
/// [`startup_grace`]). `acquired_wall` and `acquired_at` are the same instant, read from the
/// heartbeat clock and the monotonic clock after the lock attempt answered.
pub fn startup_deadline(
    heartbeat: Option<OffsetDateTime>,
    acquired_wall: OffsetDateTime,
    acquired_at: Instant,
) -> Instant {
    acquired_at + LeaseTiming::PRODUCTION.startup_grace(heartbeat, acquired_wall)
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
    timing: LeaseTiming,
}

impl LeaderLease {
    pub(crate) fn new(
        config: &ServerConfig,
        store: Arc<dyn Store>,
        clock: Arc<dyn Clock>,
        timing: LeaseTiming,
    ) -> Self {
        let election = match (&config.role, &config.backend) {
            (ServerRole::Web, _) => Election::Disabled,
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
            timing,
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
            tokio::time::sleep(self.timing.poll_every).await;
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
        let (acquired_at, acquired_wall, first) = loop {
            self.queries.fetch_add(1, Ordering::Relaxed);
            let acquired = connection.try_acquire().await?;
            let first = std::mem::replace(booting, false);
            if acquired {
                // Read after the attempt answered, not before it was sent: the previous
                // leader may have stamped while the attempt was in transit, and every
                // deadline and the first stamp below must be later than that stamp.
                break (Instant::now(), self.clock.now(), first);
            }
            tokio::time::sleep(self.timing.poll_every).await;
        };
        let start_at = if first {
            // Read the previous leader's heartbeat before this replica stamps its own.
            match tokio::time::timeout(IO_TIMEOUT, self.store.leader_heartbeat()).await {
                Ok(Ok(heartbeat)) => {
                    acquired_at
                        + self
                            .timing
                            .startup_grace(heartbeat.map(|h| h.beat_at), acquired_wall)
                }
                Ok(Err(e)) => {
                    eprintln!("axl: reading the leader heartbeat: {e}; waiting the takeover grace");
                    acquired_at + self.timing.takeover_grace()
                }
                Err(_) => {
                    eprintln!(
                        "axl: reading the leader heartbeat timed out; waiting the takeover grace"
                    );
                    acquired_at + self.timing.takeover_grace()
                }
            }
        } else {
            acquired_at + self.timing.takeover_grace()
        };
        // Stamped on the lock session before work can start: if the session is lost first,
        // the stamp fails and the term never starts; once stored, a replica booting after
        // this session ends waits out this term's window too. The stamp is the acquisition
        // instant, so with synchronised clocks it is never older than the stamp it replaces
        // (the previous session ended before this acquisition). If skew makes the stored
        // stamp later, `startup_deadline` already waited the whole window for it, and this
        // stamp still bounds the previous term: that term ends within one window of this
        // acquisition, so a replica waiting out this stamp's window waits out both.
        self.queries.fetch_add(1, Ordering::Relaxed);
        connection
            .beat_before(Instant::now() + IO_TIMEOUT, &self.holder, acquired_wall)
            .await?;
        tokio::select! {
            biased;
            result = monitor(&mut connection, acquired_at, self) => result,
            () = async {
                tokio::time::sleep_until(start_at).await;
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
    lease: &LeaderLease,
) -> sqlx::Result<()> {
    loop {
        let next_probe = last_probe + lease.timing.poll_every;
        tokio::time::sleep_until(next_probe).await;
        // A successful probe extends the term to one window past this instant. The probe is
        // the heartbeat write itself, stamped with this instant, so the term renews only
        // when its stamp is stored: a replica that wins the lock after this session ends
        // never reads an older stamp than the term it could overlap.
        last_probe = Instant::now();
        let beat_at = lease.clock.now();
        lease.queries.fetch_add(1, Ordering::Relaxed);
        connection
            .beat_before(next_probe + IO_TIMEOUT, &lease.holder, beat_at)
            .await?;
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
