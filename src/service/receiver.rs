//! Receiver leases (harness adapters design, "Receiver lease"): which `axl watch` process,
//! if any, speaks for an idle session that its harness wakes from the inside (a monitor).
//!
//! Step 1a keeps the lease in memory on the server. That is safe because the server runs as
//! a single replica; a restart drops every lease and live watchers re-claim on their next
//! renewal. Step 1b moves it to the store behind the same trait.

use std::collections::HashMap;
use std::sync::Mutex;

use time::OffsetDateTime;

use crate::domain::SessionId;

/// One claim (or renewal) of a session's receiver lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimReceiver {
    pub session: SessionId,
    /// The watcher's own id; the same id renews.
    pub receiver: String,
    /// The lease ends at this time unless renewed.
    pub until: OffsetDateTime,
    /// Take the lease over from another live holder (a re-armed waiter of the same harness).
    pub replace: bool,
}

/// What a claim found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiverClaim {
    /// This receiver holds the lease until the given time.
    Held { until: OffsetDateTime },
    /// Another receiver holds an unexpired lease.
    Taken {
        holder: String,
        until: OffsetDateTime,
    },
}

/// The guarded lease: one claim wins, whoever asks.
pub trait ReceiverLeases: Send + Sync {
    /// Claims the lease for `c.receiver`. It succeeds when nobody holds an unexpired lease,
    /// when `c.receiver` already holds it, or with `replace`.
    fn claim(&self, c: ClaimReceiver, now: OffsetDateTime) -> ReceiverClaim;
    /// Extends the lease to `until`, only for its current holder (a taken-over watcher's
    /// renewal fails, so it can exit quietly).
    fn renew(&self, session: SessionId, receiver: &str, until: OffsetDateTime) -> bool;
    /// Whether any receiver holds an unexpired lease for `session`.
    fn live(&self, session: SessionId, now: OffsetDateTime) -> bool;
}

/// The in-memory lease table (step 1a).
#[derive(Default)]
pub struct MemoryLeases {
    leases: Mutex<HashMap<SessionId, (String, OffsetDateTime)>>,
}

impl MemoryLeases {
    pub fn new() -> Self {
        Self::default()
    }
}

impl ReceiverLeases for MemoryLeases {
    fn claim(&self, c: ClaimReceiver, now: OffsetDateTime) -> ReceiverClaim {
        let mut leases = self.leases.lock().expect("lease lock");
        if let Some((holder, until)) = leases.get(&c.session)
            && *until > now
            && *holder != c.receiver
            && !c.replace
        {
            return ReceiverClaim::Taken {
                holder: holder.clone(),
                until: *until,
            };
        }
        leases.insert(c.session, (c.receiver, c.until));
        ReceiverClaim::Held { until: c.until }
    }

    fn renew(&self, session: SessionId, receiver: &str, until: OffsetDateTime) -> bool {
        let mut leases = self.leases.lock().expect("lease lock");
        match leases.get_mut(&session) {
            Some((holder, end)) if holder == receiver => {
                *end = until;
                true
            }
            _ => false,
        }
    }

    fn live(&self, session: SessionId, now: OffsetDateTime) -> bool {
        self.leases
            .lock()
            .expect("lease lock")
            .get(&session)
            .is_some_and(|(_, until)| *until > now)
    }
}
