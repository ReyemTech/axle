//! Prometheus metrics: one [`Metrics`] per server, held in `AppState` and handed to the
//! services that count things. `GET /metrics` on the separate `AXL_METRICS_BIND` listener
//! encodes it as OpenMetrics text (see `http::metrics_router`).
//!
//! Every metric name starts `axl_`, counters end `_total`, and every label value comes from
//! a closed set (`as_str` of a domain enum), so the number of series is bounded.

use std::fmt::Write as _;
use std::sync::Arc;

use prometheus_client::encoding::{EncodeLabelSet, EncodeLabelValue, LabelValueEncoder};
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::info::Info;
use prometheus_client::registry::Registry;

use crate::domain::{WakeOutcome, WakeTrigger};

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

/// The server's metrics and the registry that encodes them. Cheap to share as
/// `Arc<Metrics>`; every update is an atomic operation.
pub struct Metrics {
    registry: Registry,
    wakes: Family<WakeLabels, Counter>,
    sse_subscribers: Family<SseLabels, Gauge>,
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
        Self {
            registry,
            wakes,
            sse_subscribers,
        }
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
