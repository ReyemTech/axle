//! Per-request timing: every request lands in `axl_http_request_seconds{route,method,status}`,
//! and every `/ui` response carries a `Server-Timing` header (`total`, and `store` with the
//! number of store calls the request made and their summed time).

use std::sync::Arc;
use std::time::Instant;

use axum::extract::{MatchedPath, Request, State};
use axum::http::{HeaderValue, Method};
use axum::middleware::Next;
use axum::response::Response;

use super::AppState;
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
    if ui {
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
