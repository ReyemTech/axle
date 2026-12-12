//! Cross-replica delivery through the PostgreSQL event outbox.

mod common;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_event_published_on_one_app_state_reaches_another_with_its_variant() {
    use std::sync::Arc;
    use std::time::Duration;

    use axle::clock::TestClock;
    use axle::config::ServerConfig;
    use axle::domain::{SessionId, TaskId, WakeTrigger};
    use axle::events::Event;
    use axle::http::AppState;
    use time::macros::datetime;

    let (store, _file) = crate::common::sqlite_store().await;
    let clock = Arc::new(TestClock::new(datetime!(2026-12-10 12:00 UTC)));
    let config = ServerConfig::from_lookup(|key| match key {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        _ => None,
    })
    .unwrap();
    let api = AppState::new(store.clone(), clock.clone(), config.clone());
    let worker = AppState::new(store, clock, config);
    api.bus.wait_relay_ready().await;
    worker.bus.wait_relay_ready().await;
    let mut api_events = api.bus.subscribe();
    let mut api_local = api.bus.subscribe_local();
    let api_published = api.bus.published();

    worker
        .bus
        .publish(Event::WakeRequested {
            session: SessionId::new(),
            task: Some(TaskId::new()),
            trigger: WakeTrigger::Queue,
            text: "cross-replica wake".into(),
            steer_ok: false,
            id: Some("wake-cross-replica-test".into()),
        })
        .await
        .unwrap();

    let received = tokio::time::timeout(Duration::from_secs(5), api_events.recv())
        .await
        .expect("API replica should receive the worker's outbox event")
        .expect("event relay should not lag");
    assert!(matches!(
        received,
        Event::WakeRequested {
            text,
            id: Some(id),
            ..
        } if text == "cross-replica wake" && id == "wake-cross-replica-test"
    ));
    // The UI's snapshot cache keys on `published`: a relayed change must invalidate it.
    assert!(api.bus.published() > api_published);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), api_local.recv())
            .await
            .is_err()
    );
}

#[cfg(feature = "pg-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_event_published_on_one_app_state_reaches_another_with_its_variant() {
    use std::sync::Arc;
    use std::time::Duration;

    use axle::clock::TestClock;
    use axle::config::ServerConfig;
    use axle::domain::{SessionId, TaskId, WakeTrigger};
    use axle::events::Event;
    use axle::http::AppState;
    use time::macros::datetime;

    let (store, schema) = crate::common::pg_store().await;
    let clock = Arc::new(TestClock::new(datetime!(2026-12-10 12:00 UTC)));
    let config = ServerConfig::from_lookup(|key| match key {
        "DATABASE_URL" => Some("postgres://localhost/axle-test".into()),
        _ => None,
    })
    .unwrap();
    let api = AppState::new(store.clone(), clock.clone(), config.clone());
    let worker = AppState::new(store, clock, config);
    api.bus.wait_relay_ready().await;
    worker.bus.wait_relay_ready().await;
    let mut api_events = api.bus.subscribe();

    worker
        .bus
        .publish(Event::WakeRequested {
            session: SessionId::new(),
            task: Some(TaskId::new()),
            trigger: WakeTrigger::Queue,
            text: "cross-replica wake".into(),
            steer_ok: false,
            id: Some("wake-cross-replica-test".into()),
        })
        .await
        .unwrap();

    let received = tokio::time::timeout(Duration::from_secs(5), api_events.recv())
        .await
        .expect("API replica should receive the worker's outbox event")
        .expect("event relay should not lag");
    assert!(matches!(
        received,
        Event::WakeRequested {
            text,
            id: Some(id),
            ..
        } if text == "cross-replica wake" && id == "wake-cross-replica-test"
    ));

    schema.drop().await;
}
