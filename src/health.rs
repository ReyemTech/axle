//! The server health window: the last hour of request timings, pool waits, background loop
//! passes and slow UI requests, kept in this process for `/ui/admin/health`.
//!
//! It is independent of Prometheus: [`crate::metrics::Metrics`] owns one and feeds it from the
//! same points that feed its series (`http::timing`, the pool observer, the tick timers), so
//! the page works with `AXL_METRICS_BIND` unset and on SQLite.
//!
//! Memory is bounded: [`SLOTS`] one-minute slots, each with at most [`MAX_ROUTES`] route
//! patterns (more fall into [`OTHER_ROUTES`]) and a fixed-bucket histogram per route; one
//! entry per background loop; and the last [`SLOW_KEEP`] slow requests. Each slot has its own
//! lock, held only to add one reading, so requests in different minutes never contend and
//! requests in the same minute wait only for a few additions.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use time::{Duration, OffsetDateTime};

use crate::clock::Clock;
use crate::metrics::TickLoop;
use crate::store::metered::MethodTally;

/// One-minute slots kept: one hour.
pub const SLOTS: usize = 60;

/// Route patterns one slot keeps apart; requests on further routes in that minute count
/// under [`OTHER_ROUTES`].
pub const MAX_ROUTES: usize = 128;

/// The route a slot counts requests under once it holds [`MAX_ROUTES`] routes.
pub const OTHER_ROUTES: &str = "(other routes)";

/// Slow requests kept, newest first.
pub const SLOW_KEEP: usize = 50;

/// Upper bounds of the request latency buckets, in milliseconds; a further bucket holds
/// everything slower.
pub const LATENCY_BOUNDS_MS: [f64; 15] = [
    1.0, 2.0, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0, 1500.0, 2500.0, 5000.0, 10000.0,
    30000.0,
];

/// Upper bounds of the pool acquire-wait buckets, in milliseconds (as
/// `axl_db_pool_acquire_seconds`), plus a further bucket.
pub const POOL_BOUNDS_MS: [f64; 9] = [0.1, 0.5, 1.0, 5.0, 25.0, 100.0, 500.0, 1000.0, 5000.0];

const LAT_N: usize = LATENCY_BOUNDS_MS.len() + 1;
const POOL_N: usize = POOL_BOUNDS_MS.len() + 1;

fn bucket_of(bounds: &[f64], ms: f64) -> usize {
    bounds.iter().position(|b| ms <= *b).unwrap_or(bounds.len())
}

fn ms_of(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// A quantile read from a fixed-bucket histogram: interpolated inside its bucket, as
/// Prometheus' `histogram_quantile` does. `over` means it fell above the last bound, so `ms`
/// is only a floor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quantile {
    pub ms: f64,
    pub over: bool,
}

impl std::fmt::Display for Quantile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.over {
            write!(f, "> {}", fmt_ms(self.ms))
        } else {
            f.write_str(&fmt_ms(self.ms))
        }
    }
}

/// A duration in milliseconds as the page shows it, with its unit.
pub fn fmt_ms(ms: f64) -> String {
    if ms >= 1000.0 {
        format!("{:.2} s", ms / 1000.0)
    } else if ms >= 10.0 {
        format!("{ms:.0} ms")
    } else {
        format!("{ms:.1} ms")
    }
}

/// The `q` quantile (0 to 1) of `counts` over `bounds`; `None` with no observations.
fn quantile(bounds: &[f64], counts: &[u64], q: f64) -> Option<Quantile> {
    let total: u64 = counts.iter().sum();
    if total == 0 {
        return None;
    }
    let rank = q * total as f64;
    let mut seen = 0u64;
    for (i, n) in counts.iter().enumerate() {
        let before = seen;
        seen += n;
        if *n > 0 && seen as f64 >= rank {
            let Some(upper) = bounds.get(i) else {
                return Some(Quantile {
                    ms: bounds.last().copied().unwrap_or(0.0),
                    over: true,
                });
            };
            let lower = if i == 0 { 0.0 } else { bounds[i - 1] };
            let within = ((rank - before as f64) / *n as f64).clamp(0.0, 1.0);
            return Some(Quantile {
                ms: lower + (upper - lower) * within,
                over: false,
            });
        }
    }
    None
}

#[derive(Debug, Clone, Default)]
struct RouteAcc {
    count: u64,
    latency: [u64; LAT_N],
    store_calls: u64,
}

impl RouteAcc {
    fn add(&mut self, other: &Self) {
        self.count += other.count;
        self.store_calls += other.store_calls;
        for (a, b) in self.latency.iter_mut().zip(other.latency.iter()) {
            *a += b;
        }
    }
}

#[derive(Debug, Default)]
struct Slot {
    /// The minute (Unix seconds / 60) this slot holds; a reading for a later minute clears it.
    minute: i64,
    routes: HashMap<String, RouteAcc>,
    pool: [u64; POOL_N],
}

impl Slot {
    fn reset(&mut self, minute: i64) {
        self.minute = minute;
        self.routes.clear();
        self.pool = [0; POOL_N];
    }
}

#[derive(Debug, Clone, Default)]
struct LoopState {
    last_at: Option<OffsetDateTime>,
    last_took: Option<std::time::Duration>,
    runs: u64,
    errors_total: u64,
    last_error_at: Option<OffsetDateTime>,
    /// Failed passes per minute (minute, count), newest first, at most [`SLOTS`] minutes.
    error_minutes: VecDeque<(i64, u64)>,
}

/// One route's requests over a window.
#[derive(Debug, Clone, PartialEq)]
pub struct RouteSummary {
    /// The matched route pattern (`/ui/tasks/{id}`), `unmatched`, or [`OTHER_ROUTES`].
    pub route: String,
    pub requests: u64,
    pub p50: Quantile,
    pub p95: Quantile,
    pub p99: Quantile,
    /// Store calls per request, on average.
    pub mean_store_calls: f64,
}

/// The window's readings over one span.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowSummary {
    /// Slowest p95 first.
    pub routes: Vec<RouteSummary>,
    pub requests: u64,
    /// Pool checkouts in the span and their wait's 95th percentile.
    pub pool_acquires: u64,
    pub pool_wait_p95: Option<Quantile>,
}

/// One background loop's passes.
#[derive(Debug, Clone, PartialEq)]
pub struct LoopSummary {
    pub r#loop: TickLoop,
    /// When its last pass ended; `None` if it has not run in this process.
    pub last_at: Option<OffsetDateTime>,
    pub last_took: Option<std::time::Duration>,
    /// Passes since the process started.
    pub runs: u64,
    /// Failed passes since the process started, and in the last hour.
    pub errors_total: u64,
    pub errors_last_hour: u64,
    pub last_error_at: Option<OffsetDateTime>,
}

/// One `slow ui request` (`http::timing`), as its log line has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlowRequest {
    pub at: OffsetDateTime,
    pub method: &'static str,
    pub route: String,
    pub status: u16,
    pub total: std::time::Duration,
    pub store: std::time::Duration,
    pub calls: u64,
    pub acquires: u64,
    pub acquire_wait: std::time::Duration,
    /// The store methods that took longest.
    pub top: Vec<MethodTally>,
}

/// The rolling window. See the module docs.
pub struct HealthWindow {
    clock: Arc<dyn Clock>,
    started_at: OffsetDateTime,
    slots: Box<[Mutex<Slot>]>,
    loops: Mutex<Vec<LoopState>>,
    slow: Mutex<VecDeque<SlowRequest>>,
}

impl std::fmt::Debug for HealthWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HealthWindow").finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn minute_of(t: OffsetDateTime) -> i64 {
    t.unix_timestamp().div_euclid(60)
}

impl HealthWindow {
    /// A window that reads the time from `clock`; the process's uptime counts from now.
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        let started_at = clock.now();
        Self {
            clock,
            started_at,
            slots: (0..SLOTS).map(|_| Mutex::new(Slot::default())).collect(),
            loops: Mutex::new(vec![LoopState::default(); TickLoop::ALL.len()]),
            slow: Mutex::new(VecDeque::with_capacity(SLOW_KEEP)),
        }
    }

    /// The current time, from the window's clock.
    pub fn now(&self) -> OffsetDateTime {
        self.clock.now()
    }

    /// How long since the window (and with it the server) started.
    pub fn uptime(&self) -> Duration {
        (self.clock.now() - self.started_at).max(Duration::ZERO)
    }

    /// The slot of the current minute, cleared first if it held an older minute.
    fn current(&self) -> MutexGuard<'_, Slot> {
        let minute = minute_of(self.clock.now());
        let idx = usize::try_from(minute.rem_euclid(SLOTS as i64)).unwrap_or(0);
        let mut slot = lock(&self.slots[idx]);
        if slot.minute != minute {
            slot.reset(minute);
        }
        slot
    }

    /// Records one finished request on `route` (a route pattern, never a raw path).
    pub fn request(&self, route: &str, took: std::time::Duration, store_calls: u64) {
        let bucket = bucket_of(&LATENCY_BOUNDS_MS, ms_of(took));
        let mut slot = self.current();
        let key = if slot.routes.contains_key(route) || slot.routes.len() < MAX_ROUTES {
            route
        } else {
            OTHER_ROUTES
        };
        if !slot.routes.contains_key(key) {
            slot.routes.insert(key.to_string(), RouteAcc::default());
        }
        let Some(acc) = slot.routes.get_mut(key) else {
            return;
        };
        acc.count += 1;
        acc.latency[bucket] += 1;
        acc.store_calls += store_calls;
    }

    /// Records one pool checkout's wait.
    pub fn pool_acquire(&self, waited: std::time::Duration) {
        let bucket = bucket_of(&POOL_BOUNDS_MS, ms_of(waited));
        self.current().pool[bucket] += 1;
    }

    /// Records one pass of `r#loop` that just ended.
    pub fn tick(&self, r#loop: TickLoop, took: std::time::Duration) {
        let now = self.clock.now();
        let mut loops = lock(&self.loops);
        if let Some(s) = loops.get_mut(loop_index(r#loop)) {
            s.last_at = Some(now);
            s.last_took = Some(took);
            s.runs += 1;
        }
    }

    /// Records one failed pass of `r#loop`.
    pub fn tick_error(&self, r#loop: TickLoop) {
        let now = self.clock.now();
        let mut loops = lock(&self.loops);
        if let Some(s) = loops.get_mut(loop_index(r#loop)) {
            s.errors_total += 1;
            s.last_error_at = Some(now);
            let minute = minute_of(now);
            match s.error_minutes.front_mut() {
                Some((m, n)) if *m == minute => *n += 1,
                _ => {
                    s.error_minutes.push_front((minute, 1));
                    s.error_minutes.truncate(SLOTS);
                }
            }
        }
    }

    /// Keeps one slow request, dropping the oldest beyond [`SLOW_KEEP`].
    pub fn slow_request(&self, entry: SlowRequest) {
        let mut slow = lock(&self.slow);
        if slow.len() == SLOW_KEEP {
            slow.pop_back();
        }
        slow.push_front(entry);
    }

    /// The readings of the last `minutes` minutes (the current one included), up to
    /// [`SLOTS`].
    pub fn summary(&self, minutes: usize) -> WindowSummary {
        let minutes = i64::try_from(minutes.clamp(1, SLOTS)).unwrap_or(1);
        let now = minute_of(self.clock.now());
        let mut routes: HashMap<String, RouteAcc> = HashMap::new();
        let mut pool = [0u64; POOL_N];
        for slot in &self.slots[..] {
            let slot = lock(slot);
            let age = now - slot.minute;
            if !(0..minutes).contains(&age) {
                continue;
            }
            for (route, acc) in &slot.routes {
                routes.entry(route.clone()).or_default().add(acc);
            }
            for (a, b) in pool.iter_mut().zip(slot.pool.iter()) {
                *a += b;
            }
        }
        let zero = Quantile {
            ms: 0.0,
            over: false,
        };
        let mut out: Vec<RouteSummary> = routes
            .into_iter()
            .filter(|(_, a)| a.count > 0)
            .map(|(route, a)| {
                let q = |p| quantile(&LATENCY_BOUNDS_MS, &a.latency, p).unwrap_or(zero);
                RouteSummary {
                    route,
                    requests: a.count,
                    p50: q(0.5),
                    p95: q(0.95),
                    p99: q(0.99),
                    mean_store_calls: a.store_calls as f64 / a.count as f64,
                }
            })
            .collect();
        out.sort_by(|a, b| {
            b.p95
                .over
                .cmp(&a.p95.over)
                .then(b.p95.ms.total_cmp(&a.p95.ms))
                .then(b.requests.cmp(&a.requests))
                .then(a.route.cmp(&b.route))
        });
        WindowSummary {
            requests: out.iter().map(|r| r.requests).sum(),
            routes: out,
            pool_acquires: pool.iter().sum(),
            pool_wait_p95: quantile(&POOL_BOUNDS_MS, &pool, 0.95),
        }
    }

    /// Every background loop, in [`TickLoop::ALL`] order.
    pub fn loops(&self) -> Vec<LoopSummary> {
        let now = minute_of(self.clock.now());
        let window = i64::try_from(SLOTS).unwrap_or(60);
        let loops = lock(&self.loops);
        TickLoop::ALL
            .iter()
            .zip(loops.iter())
            .map(|(l, s)| LoopSummary {
                r#loop: *l,
                last_at: s.last_at,
                last_took: s.last_took,
                runs: s.runs,
                errors_total: s.errors_total,
                errors_last_hour: s
                    .error_minutes
                    .iter()
                    .filter(|(m, _)| (0..window).contains(&(now - m)))
                    .map(|(_, n)| n)
                    .sum(),
                last_error_at: s.last_error_at,
            })
            .collect()
    }

    /// The kept slow requests, newest first.
    pub fn slow_requests(&self) -> Vec<SlowRequest> {
        lock(&self.slow).iter().cloned().collect()
    }

    /// Route entries held across every slot (for the memory bound's test).
    pub fn route_entries(&self) -> usize {
        self.slots.iter().map(|s| lock(s).routes.len()).sum()
    }
}

fn loop_index(r#loop: TickLoop) -> usize {
    TickLoop::ALL.iter().position(|l| *l == r#loop).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantile_interpolates_inside_a_bucket() {
        // 10 observations in (5, 10] ms: the median is halfway.
        let mut counts = [0u64; LAT_N];
        counts[3] = 10;
        let q = quantile(&LATENCY_BOUNDS_MS, &counts, 0.5).unwrap();
        assert!((q.ms - 7.5).abs() < 1e-9, "{q:?}");
        assert!(!q.over);
        counts[LAT_N - 1] = 90;
        let q = quantile(&LATENCY_BOUNDS_MS, &counts, 0.95).unwrap();
        assert!(q.over);
        assert_eq!(q.to_string(), "> 30.00 s");
        assert_eq!(quantile(&LATENCY_BOUNDS_MS, &[0; LAT_N], 0.5), None);
    }

    #[test]
    fn counts_every_loop_error_of_the_last_hour() {
        let clock = Arc::new(crate::clock::TestClock::new(
            time::macros::datetime!(2026-12-13 10:00 UTC),
        ));
        let window = HealthWindow::new(clock.clone());
        for _ in 0..100 {
            window.tick_error(TickLoop::Wake);
        }
        clock.advance(Duration::minutes(30));
        for _ in 0..50 {
            window.tick_error(TickLoop::Wake);
        }
        let wake = |w: &HealthWindow| {
            w.loops()
                .into_iter()
                .find(|l| l.r#loop == TickLoop::Wake)
                .unwrap()
        };
        assert_eq!(wake(&window).errors_last_hour, 150);
        clock.advance(Duration::minutes(40));
        let l = wake(&window);
        assert_eq!(l.errors_last_hour, 50);
        assert_eq!(l.errors_total, 150);
        assert!(l.last_error_at.is_some());
    }

    #[test]
    fn formats_units() {
        assert_eq!(fmt_ms(2.345), "2.3 ms");
        assert_eq!(fmt_ms(250.0), "250 ms");
        assert_eq!(fmt_ms(1500.0), "1.50 s");
    }
}
