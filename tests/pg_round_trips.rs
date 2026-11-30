//! What binding the scope costs a read on Postgres, in round trips.
//!
//! The store and a bare pool talk to the server through a counting proxy: every read on the
//! client side of a connection is one flight, and a client that waits for each answer sends
//! one flight per round trip. A bare query costs the query plus the check sqlx runs when the
//! connection goes back to the pool. A scoped read adds the `BEGIN; SELECT set_config(…)`
//! batch; its `ROLLBACK` rides with that check.
#![cfg(feature = "pg-tests")]

#[macro_use]
mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axle::domain::ProjectId;
use axle::store::Store;
use axle::store::postgres::PostgresStore;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Forwards connections to `upstream`, counting the client's flights.
async fn counting_proxy(upstream: String) -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let flights = Arc::new(AtomicUsize::new(0));
    let counter = flights.clone();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let server = TcpStream::connect(&upstream).await.unwrap();
            let (mut cr, mut cw) = client.into_split();
            let (mut sr, mut sw) = server.into_split();
            let counter = counter.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 64 * 1024];
                while let Ok(n @ 1..) = cr.read(&mut buf).await {
                    counter.fetch_add(1, Ordering::SeqCst);
                    if sw.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            });
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut sr, &mut cw).await;
            });
        }
    });
    (port, flights)
}

/// The flights `op` costs, once its statements are prepared and its connection is back in
/// the pool, averaged over `RUNS`.
async fn flights_of<F, Fut>(pool: &PgPool, flights: &AtomicUsize, op: F) -> f64
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    const RUNS: usize = 20;
    // Prepare the statements first.
    for _ in 0..3 {
        op().await;
        settle(pool).await;
    }
    let before = flights.load(Ordering::SeqCst);
    for _ in 0..RUNS {
        op().await;
        settle(pool).await;
    }
    (flights.load(Ordering::SeqCst) - before) as f64 / RUNS as f64
}

/// Waits until the pool's one connection is idle again (its release check sent).
async fn settle(pool: &PgPool) {
    for _ in 0..200 {
        if pool.num_idle() == 1 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    panic!("the connection did not come back to the pool");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pg_round_trips() {
    let schema = common::pg_bare_schema().await;
    let options = schema.options();
    let upstream = format!("{}:{}", options.get_host(), options.get_port());
    let (port, flights) = counting_proxy(upstream).await;
    let through_proxy = || {
        PgPoolOptions::new()
            .max_connections(1)
            .min_connections(1)
            .connect_with(options.clone().host("127.0.0.1").port(port))
    };

    let store_pool = through_proxy().await.unwrap();
    let store = PostgresStore::from_pool(store_pool.clone()).await.unwrap();
    let bare = through_proxy().await.unwrap();
    let id = ProjectId::new();

    let bare_flights = flights_of(&bare, &flights, || async {
        let _: Option<(String,)> = sqlx::query_as("SELECT key FROM projects WHERE id = $1")
            .bind(id.as_uuid())
            .fetch_optional(&bare)
            .await
            .unwrap();
    })
    .await;
    let scoped_flights = flights_of(&store_pool, &flights, || async {
        assert!(store.get_project(id).await.unwrap().is_none());
    })
    .await;

    println!("pg_round_trips: bare query {bare_flights} round trips, scoped read {scoped_flights}");
    assert!(
        scoped_flights - bare_flights <= 1.0,
        "a scoped read costs {scoped_flights} round trips, a bare query {bare_flights}"
    );

    bare.close().await;
    store_pool.close().await;
    schema.drop().await;
}
