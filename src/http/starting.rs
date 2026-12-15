//! The server's port while it starts: `axl serve` binds its listener first and answers here
//! while the store opens and migrates, so an orchestrator's liveness probe sees a live
//! process instead of a closed port and does not kill a long migration (which then rolls
//! back and starts over, forever).
//!
//! `GET /healthz` answers 200 `ok`; `GET /readyz` and every other request answer 503
//! `starting`, so no traffic is routed here. Both carry the version headers, as the full
//! router's do. `serve_while_starting` shares the listener's socket with the caller, who
//! serves the full router on its copy and then `stop`s this one.

use std::io;

use axum::Router;
use axum::http::StatusCode;
use axum::middleware;
use axum::response::IntoResponse;
use axum::routing::get;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// The 503 body every request but `/healthz` gets while the server starts.
pub const STARTING: &str = "starting";

/// The router served while starting: `/healthz` 200, everything else 503.
pub fn starting_router() -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .fallback(|| async { (StatusCode::SERVICE_UNAVAILABLE, STARTING).into_response() })
        .layer(middleware::from_fn(super::version_headers))
}

/// The starting server, running until `stop` (or until it is dropped).
pub struct Starting {
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<io::Result<()>>>,
}

impl Starting {
    /// Stops accepting on the shared socket and waits for the requests in flight. The
    /// caller's copy of the listener keeps the socket open, so a connection that arrives
    /// meanwhile waits in the backlog for the full server.
    pub async fn stop(mut self) -> io::Result<()> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        match self.task.take() {
            Some(task) => task.await.map_err(io::Error::other)?,
            None => Ok(()),
        }
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Starts answering `starting_router` on a copy of `listener`'s socket and gives the
/// listener back, for the full server once the store is ready.
pub fn serve_while_starting(listener: TcpListener) -> io::Result<(TcpListener, Starting)> {
    let listener = listener.into_std()?;
    let copy = TcpListener::from_std(listener.try_clone()?)?;
    let listener = TcpListener::from_std(listener)?;
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        axum::serve(copy, starting_router())
            .with_graceful_shutdown(async move {
                let _ = stopped.await;
            })
            .await
    });
    Ok((
        listener,
        Starting {
            stop: Some(stop),
            task: Some(task),
        },
    ))
}
