//! Per-session write throttle for the request path.
//!
//! Every MCP tool call and every `/v1/activity` or `/v1/heartbeat` request used to write the
//! session's row (`touch_tool_call` / `touch_heartbeat`) and its leases
//! (`extend_session_leases`), whether or not anything had changed since the request a
//! moment before. The readers of those values tolerate a little lag:
//!
//! - `last_heartbeat_at` is fresh for `presence_stale` (90 s by default), and the bridge
//!   beats every 30 s;
//! - `last_tool_call_at` counts in minutes (stalls, the idle renewal cap);
//! - a lease runs for its TTL (15 min by default), so renewing it every minute, or every
//!   quarter of the shortest live TTL, is as good as on every call.
//!
//! So this service decides, in process, whether a write is due: a session's tool call is
//! stamped at most every [`TOUCH_EVERY`], its presence at most every [`TOUCH_EVERY`], and
//! its leases renewed at most every [`RENEW_EVERY`] (or a quarter of its shortest live
//! TTL). The first request a session makes in this process always writes. Forgetting a
//! session only ever causes an extra write, never a missed one, so the map is bounded by
//! pruning entries whose stamps are all due anyway, and cleared outright if it still fills.
//!
//! Postgres mode (see `AppState::new`) goes further, since each store call there is its own
//! transaction of about three round trips:
//!
//! - presence is written at most every [`SessionThrottle::with_heartbeat_every`] (half of
//!   `presence_stale`, 45 s by default, but never more often than [`TOUCH_EVERY`]), so a
//!   bridge beating every 30 s writes every other beat and `last_heartbeat_at` is never
//!   older than about 60 s while beats arrive;
//! - a heartbeat whose report (turn state, wake channel, pane driver) matches the one this
//!   process last wrote for the session is not written again for [`REPORT_EVERY`]
//!   ([`SessionThrottle::beat_report`]); the heartbeat handler also checks it against the
//!   session row it reads anyway, so a change made by any other path still writes at once.
//!   A newer report time alone is still written (just the time, with no routing), so the
//!   store's ordering guard keeps rejecting older reports.
//!
//! One server process runs one `AppState`, whose store is bound to one scope; the throttle
//! lives in that state, so its session keys never mix scopes.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use time::{Duration, OffsetDateTime};

use crate::clock::Clock;
use crate::domain::SessionId;

/// Shortest gap between two tool-call (or two presence) writes of one session.
pub const TOUCH_EVERY: Duration = Duration::seconds(30);
/// Longest gap between two lease renewals of a session that holds a live lease, and the
/// gap between two checks of a session that holds none.
pub const RENEW_EVERY: Duration = Duration::seconds(60);
/// Postgres mode: longest time an unchanged heartbeat report (turn state, wake channel, pane
/// driver) goes without being written again, so the stored report time and the routing a
/// written idle report triggers still happen now and then.
pub const REPORT_EVERY: Duration = Duration::minutes(5);
/// Most sessions tracked at once; past it, stale entries are pruned (then all, if needed).
pub const MAX_SESSIONS: usize = 65_536;
/// How often the map is swept for entries that no longer hold anything back.
const PRUNE_EVERY: Duration = Duration::seconds(60);

#[derive(Debug, Clone, Copy, Default)]
struct Stamps {
    /// The last `touch_tool_call` written from this process.
    tool_call: Option<OffsetDateTime>,
    /// The last write of `last_heartbeat_at` from this process (a tool-call touch sets it
    /// too).
    heartbeat: Option<OffsetDateTime>,
    /// When the next lease renewal is due; `None` is now.
    renew_due: Option<OffsetDateTime>,
    /// Bumped whenever the session's leases may have changed (a claim, a resume), so a
    /// renewal check that read the leases before the change does not postpone the next one.
    lease_epoch: u64,
    /// Postgres mode: the last heartbeat report written from this process.
    report: Option<Written>,
}

impl Stamps {
    /// Whether every stamp is due at `now`, so dropping the entry changes nothing.
    fn idle(&self, now: OffsetDateTime, heartbeat_every: Duration) -> bool {
        self.tool_call.is_none_or(|t| now - t >= TOUCH_EVERY)
            && self.heartbeat.is_none_or(|t| now - t >= heartbeat_every)
            && self.renew_due.is_none_or(|t| now >= t)
            && self.report.is_none_or(|w| now - w.at >= REPORT_EVERY)
    }
}

/// A heartbeat report written from this process (Postgres mode).
#[derive(Debug, Clone, Copy)]
struct Written {
    /// Its fingerprint: the turn state, wake channel and pane it reported.
    fingerprint: u64,
    /// When the whole report was last written.
    at: OffsetDateTime,
    /// The newest report time (the harness's clock) written with it.
    reported_at: Option<OffsetDateTime>,
}

/// What a heartbeat's report needs written (see [`SessionThrottle::beat_report`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeatReport {
    /// The whole report, with the routing it triggers.
    Full,
    /// Only its report time, newer than the one written: the rest is unchanged.
    Time,
    /// Nothing.
    Skip,
}

/// The receipt of a due renewal: hand it back to [`SessionThrottle::renewed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenewTicket {
    epoch: u64,
}

struct Inner {
    sessions: HashMap<SessionId, Stamps>,
    pruned_at: Option<OffsetDateTime>,
}

/// Decides when a session's touch and lease writes are due (see the module docs).
pub struct SessionThrottle {
    clock: Arc<dyn Clock>,
    max: usize,
    /// Shortest gap between two heartbeat presence writes ([`TOUCH_EVERY`] unless
    /// [`Self::with_heartbeat_every`] says otherwise).
    heartbeat_every: Duration,
    inner: Mutex<Inner>,
}

impl SessionThrottle {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self::with_capacity(clock, MAX_SESSIONS)
    }

    /// A throttle tracking at most `max` sessions (tests use a small one).
    pub fn with_capacity(clock: Arc<dyn Clock>, max: usize) -> Self {
        Self {
            clock,
            max: max.max(1),
            heartbeat_every: TOUCH_EVERY,
            inner: Mutex::new(Inner {
                sessions: HashMap::new(),
                pruned_at: None,
            }),
        }
    }

    /// Writes heartbeat presence at most every `every` (never more often than
    /// [`TOUCH_EVERY`]). Postgres mode sets half of `presence_stale`; keep it well below that
    /// threshold, so a session beating on time never looks stale.
    pub fn with_heartbeat_every(mut self, every: Duration) -> Self {
        self.heartbeat_every = every.max(TOUCH_EVERY);
        self
    }

    /// Whether a tool-call touch of `session` is due now. When it is, the touch (and the
    /// presence it implies) is recorded as written: call [`Self::touch_failed`] if the
    /// write then fails.
    pub fn tool_call_due(&self, session: SessionId) -> bool {
        let now = self.clock.now();
        self.with(session, now, |s| {
            if s.tool_call.is_some_and(|t| now - t < TOUCH_EVERY) {
                return false;
            }
            s.tool_call = Some(now);
            s.heartbeat = Some(now);
            true
        })
    }

    /// Whether a presence write (`touch_heartbeat`) of `session` is due now; recorded as
    /// written when it is.
    pub fn heartbeat_due(&self, session: SessionId) -> bool {
        let now = self.clock.now();
        self.with(session, now, |s| {
            if s.heartbeat.is_some_and(|t| now - t < self.heartbeat_every) {
                return false;
            }
            s.heartbeat = Some(now);
            true
        })
    }

    /// Postgres mode: what a heartbeat report with `fingerprint` and report time
    /// `reported_at` needs written for `session`, against the last one written from this
    /// process: [`BeatReport::Full`] when the fingerprint differs or that one is
    /// [`REPORT_EVERY`] old, [`BeatReport::Time`] when only the report time is newer,
    /// [`BeatReport::Skip`] otherwise. Records nothing: call [`Self::report_written`] (or
    /// [`Self::report_time_written`]) once it is written.
    pub fn beat_report(
        &self,
        session: SessionId,
        fingerprint: u64,
        reported_at: Option<OffsetDateTime>,
    ) -> BeatReport {
        let now = self.clock.now();
        self.with(session, now, |s| match s.report {
            Some(w) if w.fingerprint == fingerprint && now - w.at < REPORT_EVERY => {
                match (reported_at, w.reported_at) {
                    (Some(new), Some(old)) if new <= old => BeatReport::Skip,
                    (None, _) => BeatReport::Skip,
                    _ => BeatReport::Time,
                }
            }
            _ => BeatReport::Full,
        })
    }

    /// The whole heartbeat report (`fingerprint`, reported at `reported_at`) was written for
    /// `session` now.
    pub fn report_written(
        &self,
        session: SessionId,
        fingerprint: u64,
        reported_at: Option<OffsetDateTime>,
    ) {
        let now = self.clock.now();
        self.with(session, now, |s| {
            s.report = Some(Written {
                fingerprint,
                at: now,
                reported_at,
            });
        });
    }

    /// A heartbeat report of `session` failed part way: the next one is written in full.
    pub fn report_failed(&self, session: SessionId) {
        let mut inner = self.lock();
        if let Some(s) = inner.sessions.get_mut(&session) {
            s.report = None;
        }
    }

    /// Only the report time `reported_at` of `session`'s unchanged report was written.
    pub fn report_time_written(&self, session: SessionId, reported_at: OffsetDateTime) {
        let now = self.clock.now();
        self.with(session, now, |s| {
            if let Some(w) = &mut s.report {
                w.reported_at = w.reported_at.max(Some(reported_at));
            }
        });
    }

    /// A touch recorded as due did not reach the store: the next request writes again.
    pub fn touch_failed(&self, session: SessionId) {
        let mut inner = self.lock();
        if let Some(s) = inner.sessions.get_mut(&session) {
            s.tool_call = None;
            s.heartbeat = None;
        }
    }

    /// `Some` when a lease renewal of `session` is due now. The renewal is then held back
    /// for [`RENEW_EVERY`] (so concurrent requests do not all renew) until
    /// [`Self::renewed`] sets the real next time.
    pub fn renewal_due(&self, session: SessionId) -> Option<RenewTicket> {
        let now = self.clock.now();
        self.with(session, now, |s| {
            if s.renew_due.is_some_and(|t| now < t) {
                return None;
            }
            s.renew_due = Some(now + RENEW_EVERY);
            Some(RenewTicket {
                epoch: s.lease_epoch,
            })
        })
    }

    /// A due renewal ran: `shortest` is the shortest TTL among the session's live leases
    /// (`None` when it holds none). The next renewal is due after the lesser of
    /// [`RENEW_EVERY`] and a quarter of that TTL. If the session's leases changed since
    /// `ticket` was taken, the next request renews again.
    pub fn renewed(&self, session: SessionId, ticket: RenewTicket, shortest: Option<Duration>) {
        let now = self.clock.now();
        let gap = shortest.map_or(RENEW_EVERY, |ttl| RENEW_EVERY.min(ttl / 4));
        self.with(session, now, |s| {
            s.renew_due = (s.lease_epoch == ticket.epoch).then_some(now + gap);
        });
    }

    /// The session's leases may have changed (it claimed, resumed, or a due renewal
    /// failed): its next request renews.
    pub fn leases_changed(&self, session: SessionId) {
        let mut inner = self.lock();
        if let Some(s) = inner.sessions.get_mut(&session) {
            s.renew_due = None;
            s.lease_epoch = s.lease_epoch.wrapping_add(1);
        }
    }

    /// Forgets `session`: its next request writes everything again (a resumed session,
    /// whose next tool call must be recorded, e.g. to clear a loaded handoff; and whose
    /// SessionStart may have recorded another pane, which its next heartbeat then rewrites).
    pub fn forget(&self, session: SessionId) {
        let mut inner = self.lock();
        if let Some(s) = inner.sessions.get_mut(&session) {
            // Keep the epoch moving, so a renewal that is in flight does not set a due time.
            *s = Stamps {
                lease_epoch: s.lease_epoch.wrapping_add(1),
                ..Stamps::default()
            };
        }
    }

    /// How many sessions are tracked (for tests).
    pub fn len(&self) -> usize {
        self.lock().sessions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // The map only ever holds hints; a panic elsewhere while it was held leaves it usable.
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn with<T>(
        &self,
        session: SessionId,
        now: OffsetDateTime,
        f: impl FnOnce(&mut Stamps) -> T,
    ) -> T {
        let mut inner = self.lock();
        let sweep = inner.pruned_at.is_none_or(|t| now - t >= PRUNE_EVERY);
        let full = !inner.sessions.contains_key(&session) && inner.sessions.len() >= self.max;
        if full || sweep {
            let every = self.heartbeat_every;
            inner.sessions.retain(|_, s| !s.idle(now, every));
            inner.pruned_at = Some(now);
            if inner.sessions.len() >= self.max {
                // Every entry still holds a write back; dropping them all only costs writes.
                inner.sessions.clear();
            }
        }
        f(inner.sessions.entry(session).or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::TestClock;
    use time::macros::datetime;

    fn setup() -> (Arc<TestClock>, SessionThrottle) {
        let clock = Arc::new(TestClock::new(datetime!(2026-12-01 12:00 UTC)));
        let t = SessionThrottle::new(clock.clone());
        (clock, t)
    }

    #[test]
    fn the_first_touch_writes_then_waits_out_the_interval() {
        let (clock, t) = setup();
        let s = SessionId::new();
        assert!(t.tool_call_due(s), "first contact in this process writes");
        assert!(!t.tool_call_due(s));
        clock.advance(TOUCH_EVERY - Duration::SECOND);
        assert!(!t.tool_call_due(s), "still inside the interval");
        clock.advance(Duration::SECOND);
        assert!(t.tool_call_due(s), "due again once the interval passed");
        assert!(!t.tool_call_due(s));
    }

    #[test]
    fn sessions_are_independent() {
        let (_clock, t) = setup();
        let (a, b) = (SessionId::new(), SessionId::new());
        assert!(t.tool_call_due(a));
        assert!(
            t.tool_call_due(b),
            "another session's touch holds nothing back"
        );
        assert!(t.heartbeat_due(SessionId::new()));
        assert!(t.renewal_due(a).is_some());
        assert!(t.renewal_due(b).is_some());
        assert!(t.renewal_due(a).is_none());
    }

    #[test]
    fn a_tool_call_counts_as_presence_but_not_the_other_way_round() {
        let (clock, t) = setup();
        let s = SessionId::new();
        assert!(t.tool_call_due(s));
        assert!(
            !t.heartbeat_due(s),
            "the tool-call touch wrote the heartbeat too"
        );
        clock.advance(TOUCH_EVERY);
        assert!(t.heartbeat_due(s));
        assert!(t.tool_call_due(s), "a heartbeat is not a tool call");
    }

    #[test]
    fn postgres_presence_waits_half_the_stale_window_but_never_less_than_the_touch() {
        let clock = Arc::new(TestClock::new(datetime!(2026-12-01 12:00 UTC)));
        let t = SessionThrottle::new(clock.clone()).with_heartbeat_every(Duration::seconds(45));
        let s = SessionId::new();
        assert!(t.heartbeat_due(s));
        clock.advance(Duration::seconds(30));
        assert!(!t.heartbeat_due(s), "a 30 s bridge writes every other beat");
        clock.advance(Duration::seconds(30));
        assert!(t.heartbeat_due(s));
        let t = SessionThrottle::new(clock.clone()).with_heartbeat_every(Duration::seconds(10));
        assert!(t.heartbeat_due(s));
        clock.advance(Duration::seconds(10));
        assert!(!t.heartbeat_due(s), "never more often than TOUCH_EVERY");
    }

    #[test]
    fn an_unchanged_report_waits_until_it_changes_or_is_old() {
        let (clock, t) = setup();
        let s = SessionId::new();
        let at = Some(datetime!(2026-12-01 11:59 UTC));
        assert_eq!(
            t.beat_report(s, 1, at),
            BeatReport::Full,
            "nothing written yet"
        );
        assert_eq!(
            t.beat_report(s, 1, at),
            BeatReport::Full,
            "asking records nothing"
        );
        t.report_written(s, 1, at);
        assert_eq!(t.beat_report(s, 1, at), BeatReport::Skip);
        assert_eq!(t.beat_report(s, 1, None), BeatReport::Skip);
        assert_eq!(
            t.beat_report(s, 2, at),
            BeatReport::Full,
            "a change at once"
        );
        let newer = datetime!(2026-12-01 12:00 UTC);
        assert_eq!(
            t.beat_report(s, 1, Some(newer)),
            BeatReport::Time,
            "a newer report time is written, so older reports stay refused"
        );
        t.report_time_written(s, newer);
        assert_eq!(t.beat_report(s, 1, Some(newer)), BeatReport::Skip);
        assert_eq!(t.beat_report(s, 1, at), BeatReport::Skip, "older: nothing");
        clock.advance(REPORT_EVERY - Duration::SECOND);
        assert_eq!(t.beat_report(s, 1, at), BeatReport::Skip);
        clock.advance(Duration::SECOND);
        assert_eq!(
            t.beat_report(s, 1, at),
            BeatReport::Full,
            "every REPORT_EVERY"
        );
        t.report_written(s, 1, at);
        t.report_failed(s);
        assert_eq!(
            t.beat_report(s, 1, at),
            BeatReport::Full,
            "a failed one is retried"
        );
        t.report_written(s, 1, at);
        t.forget(s);
        assert_eq!(
            t.beat_report(s, 1, at),
            BeatReport::Full,
            "a register or resume (which may record a new pane) writes again"
        );
    }

    #[test]
    fn a_failed_touch_is_retried_on_the_next_request() {
        let (_clock, t) = setup();
        let s = SessionId::new();
        assert!(t.tool_call_due(s));
        t.touch_failed(s);
        assert!(t.tool_call_due(s));
    }

    #[test]
    fn renewal_follows_the_shortest_lease() {
        let (clock, t) = setup();
        let s = SessionId::new();
        let ticket = t.renewal_due(s).expect("the first renewal is due");
        assert!(t.renewal_due(s).is_none(), "held back while one runs");
        t.renewed(s, ticket, Some(Duration::minutes(15)));
        clock.advance(RENEW_EVERY - Duration::SECOND);
        assert!(t.renewal_due(s).is_none());
        clock.advance(Duration::SECOND);
        let ticket = t.renewal_due(s).expect("due after a minute");
        // A two-minute lease renews every 30 s.
        t.renewed(s, ticket, Some(Duration::minutes(2)));
        clock.advance(Duration::seconds(29));
        assert!(t.renewal_due(s).is_none());
        clock.advance(Duration::SECOND);
        assert!(t.renewal_due(s).is_some());
    }

    #[test]
    fn a_session_without_leases_is_checked_once_a_minute() {
        let (clock, t) = setup();
        let s = SessionId::new();
        let ticket = t.renewal_due(s).unwrap();
        t.renewed(s, ticket, None);
        clock.advance(Duration::seconds(59));
        assert!(t.renewal_due(s).is_none());
        clock.advance(Duration::SECOND);
        assert!(t.renewal_due(s).is_some());
    }

    #[test]
    fn a_claim_makes_the_next_renewal_due_and_beats_a_stale_check() {
        let (_clock, t) = setup();
        let s = SessionId::new();
        let ticket = t.renewal_due(s).unwrap();
        t.renewed(s, ticket, None);
        assert!(t.renewal_due(s).is_none());
        t.leases_changed(s);
        assert!(
            t.renewal_due(s).is_some(),
            "a fresh claim renews on the next call"
        );

        // A check that read "no lease" before a claim landed does not postpone the next one.
        let (_clock, t) = setup();
        let ticket = t.renewal_due(s).unwrap();
        t.leases_changed(s);
        t.renewed(s, ticket, None);
        assert!(t.renewal_due(s).is_some());
    }

    #[test]
    fn forgetting_a_session_makes_everything_due() {
        let (_clock, t) = setup();
        let s = SessionId::new();
        assert!(t.tool_call_due(s));
        let ticket = t.renewal_due(s).unwrap();
        t.forget(s);
        t.renewed(s, ticket, None);
        assert!(t.tool_call_due(s));
        assert!(t.heartbeat_due(SessionId::new()));
        assert!(t.renewal_due(s).is_some());
    }

    #[test]
    fn the_map_stays_bounded() {
        let clock = Arc::new(TestClock::new(datetime!(2026-12-01 12:00 UTC)));
        let t = SessionThrottle::with_capacity(clock.clone(), 4);
        for _ in 0..4 {
            assert!(t.tool_call_due(SessionId::new()));
        }
        assert_eq!(t.len(), 4);
        // Full of live entries: a new session clears the map rather than grow it.
        let s = SessionId::new();
        assert!(t.tool_call_due(s));
        assert_eq!(t.len(), 1);
        // Entries whose stamps are all due are swept.
        clock.advance(RENEW_EVERY + TOUCH_EVERY);
        assert!(t.tool_call_due(SessionId::new()));
        assert_eq!(t.len(), 1, "the idle entry was pruned");
    }
}
