//! Per-request timing: every request lands in `axl_http_request_seconds{route,method,status}`
//! and its store call count in `axl_store_calls_per_request{route}`,
//! and every `/ui` response carries a `Server-Timing` header (`total`, and `store` with the
//! number of store calls the request made and their summed time). A `/ui` request slower than
//! `AXL_SLOW_REQUEST_MS` also logs one `slow ui request` line with its profile
//! (`slow_line`). Each request and each slow line also go to the in-process health window
//! (`crate::health`) that `/ui/admin/health` reads.

use std::sync::Arc;
use std::time::Instant;

use axum::extract::{MatchedPath, Request, State};
use axum::http::{HeaderValue, Method};
use axum::middleware::Next;
use axum::response::Response;

use super::AppState;
use crate::health::SlowRequest;
use crate::store::metered::StoreTally;

/// The `route` label of a request no route matched (404s, scanners), so raw paths never
/// become label values.
pub const UNMATCHED: &str = "unmatched";

/// The `method` label: the standard methods by name, anything else `other`.
fn method_label(m: &Method) -> &'static str {
    match *m {
        Method::GET => "GET",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::PATCH => "PATCH",
        Method::DELETE => "DELETE",
        Method::HEAD => "HEAD",
        Method::OPTIONS => "OPTIONS",
        _ => "other",
    }
}

/// Times the request (to its response headers; a stream's body is not waited for) and,
/// under `/ui`, adds `Server-Timing`.
pub async fn request_timing(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let started = Instant::now();
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map_or(UNMATCHED, MatchedPath::as_str)
        .to_string();
    let method = method_label(req.method());
    let ui = req.uri().path().starts_with("/ui");
    let tally = Arc::new(StoreTally::default());
    let mut res = StoreTally::scope(tally.clone(), next.run(req)).await;
    let took = started.elapsed();
    state
        .metrics
        .http_request(&route, method, res.status().as_u16(), took);
    state.metrics.store_calls(&route, tally.calls());
    let health = state.metrics.health();
    health.request(&route, took, tally.calls());
    if ui {
        let slow = u64::from(state.config.slow_request_ms);
        if slow > 0 && took.as_millis() >= u128::from(slow) {
            eprintln!(
                "axl: slow ui request {method} {route} status={} {}",
                res.status().as_u16(),
                slow_line(took, &tally)
            );
            health.slow_request(SlowRequest {
                at: health.now(),
                method,
                route,
                status: res.status().as_u16(),
                total: took,
                store: tally.elapsed(),
                calls: tally.calls(),
                acquires: tally.acquires(),
                acquire_wait: tally.acquire_wait(),
                top: tally.top(SLOW_TOP),
            });
        }
        let value = format!(
            "total;dur={:.1}, store;dur={:.1};desc=\"{} calls\"",
            took.as_secs_f64() * 1000.0,
            tally.elapsed().as_secs_f64() * 1000.0,
            tally.calls()
        );
        if let Ok(v) = HeaderValue::from_str(&value) {
            res.headers_mut().insert("server-timing", v);
        }
    }
    res
}

/// How many store methods the slow request line names.
const SLOW_TOP: usize = 6;

/// The profile of one slow request, in one line: the total; the store calls (how many, their
/// summed time); the pool checkouts they made and their summed wait (on Postgres each
/// checkout is a transaction, so a call costs its statements plus two round trips); the time
/// spent outside the store (rendering, other network calls, waiting for the runtime; calls
/// run side by side can make it read low); and the methods that took longest:
///
/// `total=8312ms store=7904ms calls=812 acquires=812 acquire_wait=3ms outside_store=408ms
///  top=task_events:732/6890ms,list_tasks:13/95ms`
pub fn slow_line(took: std::time::Duration, tally: &StoreTally) -> String {
    let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
    let top: Vec<String> = tally
        .top(SLOW_TOP)
        .iter()
        .map(|m| format!("{}:{}/{:.0}ms", m.method, m.calls, ms(m.elapsed)))
        .collect();
    format!(
        "total={:.0}ms store={:.0}ms calls={} acquires={} acquire_wait={:.0}ms outside_store={:.0}ms top={}",
        ms(took),
        ms(tally.elapsed()),
        tally.calls(),
        tally.acquires(),
        ms(tally.acquire_wait()),
        ms(took.saturating_sub(tally.elapsed())),
        top.join(",")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_line_without_store_calls() {
        let line = slow_line(
            std::time::Duration::from_millis(1500),
            &StoreTally::default(),
        );
        assert_eq!(
            line,
            "total=1500ms store=0ms calls=0 acquires=0 acquire_wait=0ms outside_store=1500ms top="
        );
    }
}
