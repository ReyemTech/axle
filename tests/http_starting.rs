//! The port while `axl serve` starts (`http::starting`): `/healthz` answers 200 and
//! everything else 503 while the store migrates, so a liveness probe cannot kill a long
//! migration; then the full server takes the same socket over.

use axle::http::starting::{STARTING, serve_while_starting};
use axle::version::VERSION;
use axum::Router;
use axum::routing::get;

async fn get_text(url: &str) -> (u16, Option<String>, String) {
    let res = reqwest::Client::new()
        .get(url)
        .send()
        .await
        .expect("request");
    let status = res.status().as_u16();
    let version = res
        .headers()
        .get("x-axl-server-version")
        .map(|v| v.to_str().unwrap().to_string());
    (status, version, res.text().await.expect("body"))
}

#[tokio::test]
async fn healthz_answers_while_starting_and_the_server_takes_the_socket_over() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let (listener, starting) = serve_while_starting(listener).expect("starting");
    let base = format!("http://{}", listener.local_addr().expect("addr"));

    let (status, version, body) = get_text(&format!("{base}/healthz")).await;
    assert_eq!((status, body.as_str()), (200, "ok"));
    assert_eq!(
        version.as_deref(),
        Some(VERSION),
        "version headers on /healthz"
    );
    for path in ["/readyz", "/ui/", "/v1/tasks", "/mcp"] {
        let (status, version, body) = get_text(&format!("{base}{path}")).await;
        assert_eq!((status, body.as_str()), (503, STARTING), "{path}");
        assert_eq!(
            version.as_deref(),
            Some(VERSION),
            "version headers on {path}"
        );
    }

    // The full server takes over the same socket: the address does not change.
    let full = Router::new().route("/readyz", get(|| async { "ready" }));
    starting.stop().await.expect("stop");
    tokio::spawn(async move { axum::serve(listener, full).await });
    let (status, _, body) = get_text(&format!("{base}/readyz")).await;
    assert_eq!((status, body.as_str()), (200, "ready"));
}

/// Dropping the handle (the store failed to open) stops answering too.
#[tokio::test]
async fn dropping_the_handle_stops_the_starting_server() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (listener, starting) = serve_while_starting(listener).expect("starting");
    let (status, _, _) = get_text(&format!("http://{addr}/healthz")).await;
    assert_eq!(status, 200);
    drop(starting);
    drop(listener);
    // Give the aborted task a moment to release its copy of the socket.
    for _ in 0..50 {
        if tokio::net::TcpStream::connect(addr).await.is_err() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the port still accepts after the starting server was dropped");
}
