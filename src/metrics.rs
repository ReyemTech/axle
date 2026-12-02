//! Prometheus metrics: one [`Metrics`] per server, held in `AppState` and handed to the
//! services that count things. `GET /metrics` on the separate `AXL_METRICS_BIND` listener
//! encodes it as OpenMetrics text (see `http::metrics_router`).
//!
//! Every metric name starts `axl_`, counters end `_total`, and every label value comes from
//! a closed set (`as_str` of a domain enum), so the number of series is bounded. The one
//! exception is `axl_account_limit_used_percent`, whose `host`, `harness` and `account`
//! (the hashed account ref) are bounded by the enrolled machines.
//!
//! Gauges that describe stored state (tasks, queue, sessions, handoffs, delegations, limits,
//! unread) are read from the store at scrape time ([`Metrics::scrape`]), at most once per
//! [`SCRAPE_CACHE`], so a fast scraper cannot load the database.

use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use prometheus_client::encoding::{EncodeLabelSet, EncodeLabelValue, LabelValueEncoder};
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::info::Info;
use prometheus_client::registry::Registry;

use time::{Duration, OffsetDateTime};

use crate::domain::{HandoffState, TaskStatus, WakeOutcome, WakeTrigger};
use crate::store::{DelegationStatus, MetricsCounts, Recipient, Store};

/// How long scrape-time gauges are reused before the store is read again.
pub const SCRAPE_CACHE: Duration = Duration::seconds(15);

/// The open delegation statuses `axl_delegations_open` reports (`done` is not open).
const OPEN_DELEGATIONS: [DelegationStatus; 3] = [
    DelegationStatus::Active,
    DelegationStatus::Quiet,
    DelegationStatus::Lost,
];

/// The `Content-Type` of an encoded registry.
pub const CONTENT_TYPE: &str = "application/openmetrics-text; version=1.0.0; charset=utf-8";

/// Labels of `axl_build_info`.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct BuildLabels {
    version: &'static str,
}

/// Labels of `axl_wakes_total`.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct WakeLabels {
    pub trigger: WakeTrigger,
    pub outcome: WakeOutcome,
}

impl EncodeLabelValue for WakeTrigger {
    fn encode(&self, encoder: &mut LabelValueEncoder) -> Result<(), std::fmt::Error> {
        encoder.write_str(self.as_str())
    }
}

impl EncodeLabelValue for WakeOutcome {
    fn encode(&self, encoder: &mut LabelValueEncoder) -> Result<(), std::fmt::Error> {
        encoder.write_str(self.as_str())
    }
}

/// Which SSE endpoint a subscriber is on (`axl_sse_subscribers{stream}`).
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum SseStream {
    /// `GET /ui/live`: an open web UI page.
    Ui,
    /// `GET /v1/events`: an agent session's bridge.
    V1,
}

impl SseStream {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ui => "ui",
            Self::V1 => "v1",
        }
    }
}

impl EncodeLabelValue for SseStream {
    fn encode(&self, encoder: &mut LabelValueEncoder) -> Result<(), std::fmt::Error> {
        encoder.write_str(self.as_str())
    }
}

/// Labels of `axl_sse_subscribers`.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct SseLabels {
    stream: SseStream,
}

/// Labels of `axl_tasks`.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct TaskLabels {
    status: &'static str,
}

/// Labels of `axl_handoffs`.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct HandoffLabels {
    state: &'static str,
}

/// Labels of `axl_delegations_open`.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct DelegationLabels {
    status: &'static str,
}

/// Labels of `axl_account_limit_used_percent`: one window of one harness login.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct LimitLabels {
    host: String,
    harness: String,
    /// The stored account ref (a SHA-256 prefix or `default`), never the raw account id.
    account: String,
    window_minutes: i64,
}

/// The server's metrics and the registry that encodes them. Cheap to share as
/// `Arc<Metrics>`; every update is an atomic operation.
pub struct Metrics {
    registry: Registry,
    wakes: Family<WakeLabels, Counter>,
    sse_subscribers: Family<SseLabels, Gauge>,
    tasks: Family<TaskLabels, Gauge>,
    wake_queue_depth: Gauge,
    pending_wakes: Gauge,
    sessions_live: Gauge,
    handoffs: Family<HandoffLabels, Gauge>,
    delegations_open: Family<DelegationLabels, Gauge>,
    account_limits: Family<LimitLabels, Gauge<f64, AtomicU64>>,
    human_unread: Gauge,
    scrape_errors: Counter,
    /// When the scrape-time gauges were last read from the store; held across the read and
    /// the encode, so concurrent scrapes wait for one read instead of each running their own.
    refreshed_at: tokio::sync::Mutex<Option<OffsetDateTime>>,
}

impl std::fmt::Debug for Metrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Metrics").finish_non_exhaustive()
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl Metrics {
    pub fn new() -> Self {
        let mut registry = Registry::with_prefix("axl");
        registry.register(
            "build",
            "The running axl version; always 1",
            Info::new(BuildLabels {
                version: crate::version::VERSION,
            }),
        );
        let wakes = Family::<WakeLabels, Counter>::default();
        registry.register(
            "wakes",
            "Wake attempts logged, by what caused them and how they turned out",
            wakes.clone(),
        );
        let sse_subscribers = Family::<SseLabels, Gauge>::default();
        registry.register(
            "sse_subscribers",
            "Open server-sent event streams, by endpoint",
            sse_subscribers.clone(),
        );
        // Both streams are listed from the start, so a dashboard sees 0 rather than no data.
        for stream in [SseStream::Ui, SseStream::V1] {
            let _ = sse_subscribers.get_or_create(&SseLabels { stream });
        }
        let tasks = Family::<TaskLabels, Gauge>::default();
        registry.register("tasks", "Tasks by status", tasks.clone());
        for status in TaskStatus::ALL {
            let _ = tasks.get_or_create(&TaskLabels {
                status: status.as_str(),
            });
        }
        let wake_queue_depth = Gauge::default();
        registry.register(
            "wake_queue_depth",
            "Tasks waiting for a wake to place them with a session",
            wake_queue_depth.clone(),
        );
        let pending_wakes = Gauge::default();
        registry.register(
            "pending_wakes",
            "Deferred wakes waiting for their session to be reachable",
            pending_wakes.clone(),
        );
        let sessions_live = Gauge::default();
        registry.register(
            "sessions_live",
            "Sessions with a heartbeat within the presence window",
            sessions_live.clone(),
        );
        let handoffs = Family::<HandoffLabels, Gauge>::default();
        registry.register(
            "handoffs",
            "Session handoffs by state: every live one, plus terminal ones from the last 24 hours",
            handoffs.clone(),
        );
        for state in HandoffState::ALL {
            let _ = handoffs.get_or_create(&HandoffLabels {
                state: state.as_str(),
            });
        }
        let delegations_open = Family::<DelegationLabels, Gauge>::default();
        registry.register(
            "delegations_open",
            "Open subagent delegations by status",
            delegations_open.clone(),
        );
        for status in OPEN_DELEGATIONS {
            let _ = delegations_open.get_or_create(&DelegationLabels {
                status: status.as_str(),
            });
        }
        let account_limits = Family::<LimitLabels, Gauge<f64, AtomicU64>>::default();
        registry.register(
            "account_limit_used_percent",
            "The latest reported use of each harness login's rate-limit window, in percent",
            account_limits.clone(),
        );
        let human_unread = Gauge::default();
        registry.register(
            "human_unread",
            "Unread messages in the human owner's inbox",
            human_unread.clone(),
        );
        let scrape_errors = Counter::default();
        registry.register(
            "scrape_errors",
            "Store reads for scrape-time gauges that failed (the scrape still answers)",
            scrape_errors.clone(),
        );
        Self {
            registry,
            wakes,
            sse_subscribers,
            tasks,
            wake_queue_depth,
            pending_wakes,
            sessions_live,
            handoffs,
            delegations_open,
            account_limits,
            human_unread,
            scrape_errors,
            refreshed_at: tokio::sync::Mutex::new(None),
        }
    }

    /// One scrape: the scrape-time gauges read from `store` (unless they were read less than
    /// [`SCRAPE_CACHE`] before `now`), then the registry encoded. Each failing read bumps
    /// `axl_scrape_errors_total` and leaves its gauges at their last values; the others are
    /// still updated. Concurrent scrapes take turns, so none encodes a half-updated read.
    pub async fn scrape(
        &self,
        store: &dyn Store,
        now: OffsetDateTime,
        presence_stale: Duration,
    ) -> String {
        let mut refreshed_at = self.refreshed_at.lock().await;
        if !refreshed_at.is_some_and(|at| now >= at && now - at < SCRAPE_CACHE) {
            *refreshed_at = Some(now);
            self.refresh(store, now, presence_stale).await;
        }
        self.encode()
    }

    async fn refresh(&self, store: &dyn Store, now: OffsetDateTime, presence_stale: Duration) {
        match store.metrics_counts(now, now - presence_stale).await {
            Ok(counts) => self.set_counts(&counts),
            Err(e) => self.scrape_error("metrics_counts", &e),
        }
        match store.open_delegations(now).await {
            Ok(open) => {
                for status in OPEN_DELEGATIONS {
                    let n = open.iter().filter(|d| d.status == status).count();
                    self.delegations_open
                        .get_or_create(&DelegationLabels {
                            status: status.as_str(),
                        })
                        .set(n as i64);
                }
            }
            Err(e) => self.scrape_error("open_delegations", &e),
        }
        match store.account_limits(None).await {
            Ok(limits) => {
                // A window that is no longer stored (swept) leaves the output.
                self.account_limits.clear();
                for l in limits {
                    self.account_limits
                        .get_or_create(&LimitLabels {
                            host: l.key.host,
                            harness: l.key.harness,
                            account: l.key.account_ref,
                            window_minutes: l.window.minutes,
                        })
                        .set(l.window.used_percent);
                }
            }
            Err(e) => self.scrape_error("account_limits", &e),
        }
        match store.unread_count(Recipient::Human, None).await {
            Ok(n) => {
                self.human_unread.set(i64::try_from(n).unwrap_or(i64::MAX));
            }
            Err(e) => self.scrape_error("unread_count", &e),
        }
    }

    fn set_counts(&self, c: &MetricsCounts) {
        for status in TaskStatus::ALL {
            let n = c
                .tasks
                .iter()
                .find(|(s, _)| *s == status)
                .map_or(0, |(_, n)| *n);
            self.tasks
                .get_or_create(&TaskLabels {
                    status: status.as_str(),
                })
                .set(gauge_value(n));
        }
        for state in HandoffState::ALL {
            let n = c
                .handoffs
                .iter()
                .find(|(s, _)| *s == state)
                .map_or(0, |(_, n)| *n);
            self.handoffs
                .get_or_create(&HandoffLabels {
                    state: state.as_str(),
                })
                .set(gauge_value(n));
        }
        self.wake_queue_depth.set(gauge_value(c.queued_tasks));
        self.pending_wakes.set(gauge_value(c.pending_wakes));
        self.sessions_live.set(gauge_value(c.live_sessions));
    }

    fn scrape_error(&self, read: &str, e: &crate::store::StoreError) {
        self.scrape_errors.inc();
        eprintln!("axl: metrics: {read} failed: {e}");
    }

    /// Counts one logged wake attempt.
    pub fn wake(&self, trigger: WakeTrigger, outcome: WakeOutcome) {
        self.wakes
            .get_or_create(&WakeLabels { trigger, outcome })
            .inc();
    }

    /// Counts an open SSE stream until the returned guard is dropped.
    pub fn sse_subscriber(self: &Arc<Self>, stream: SseStream) -> SseGuard {
        self.sse_subscribers
            .get_or_create(&SseLabels { stream })
            .inc();
        SseGuard {
            metrics: self.clone(),
            stream,
        }
    }

    /// The registry as OpenMetrics text (ends with `# EOF`).
    pub fn encode(&self) -> String {
        let mut out = String::new();
        prometheus_client::encoding::text::encode(&mut out, &self.registry)
            .expect("writing to a String cannot fail");
        out
    }
}

fn gauge_value(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// One open SSE stream; dropping it (the stream ended or the client went away) takes it
/// off `axl_sse_subscribers`.
#[must_use = "the stream is only counted while the guard lives"]
pub struct SseGuard {
    metrics: Arc<Metrics>,
    stream: SseStream,
}

impl Drop for SseGuard {
    fn drop(&mut self) {
        self.metrics
            .sse_subscribers
            .get_or_create(&SseLabels {
                stream: self.stream,
            })
            .dec();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_build_info_wakes_and_sse() {
        let m = Arc::new(Metrics::new());
        m.wake(WakeTrigger::HumanPost, WakeOutcome::Sent);
        m.wake(WakeTrigger::HumanPost, WakeOutcome::Sent);
        let guard = m.sse_subscriber(SseStream::Ui);
        let text = m.encode();
        assert!(text.contains(&format!(
            "axl_build_info{{version=\"{}\"}} 1",
            crate::version::VERSION
        )));
        assert!(text.contains("axl_wakes_total{trigger=\"human_post\",outcome=\"sent\"} 2"));
        assert!(text.contains("axl_sse_subscribers{stream=\"ui\"} 1"));
        assert!(text.contains("axl_sse_subscribers{stream=\"v1\"} 0"));
        assert!(text.ends_with("# EOF\n"));
        drop(guard);
        assert!(m.encode().contains("axl_sse_subscribers{stream=\"ui\"} 0"));
    }
}
