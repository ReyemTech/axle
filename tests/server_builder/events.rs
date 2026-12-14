//! Subscribers: `Local` vs `All`, lag → `resync`, a slow subscriber lags alone.

use super::build::Recorder;
use super::*;
use axle::settings::SettingScope;

fn changed(key: &str) -> Event {
    Event::settings_changed(SettingScope::User, key)
}

#[tokio::test]
async fn local_hears_this_replica_and_all_hears_relayed_events_too() {
    let local = Arc::new(Recorder::default());
    let all = Arc::new(Recorder::default());
    let mut server = builder()
        .await
        .with_event_subscriber(SubscriberSpec::new("local", Source::Local, local.clone()))
        .with_event_subscriber(SubscriberSpec::new("all", Source::All, all.clone()))
        .build()
        .unwrap();
    let running = server.start().await.unwrap();
    let scope = server.context().scopes()[0].clone();
    scope.publish(changed("mine")).await.unwrap();
    // Another replica's event: an outbox row with a foreign origin, which the relay picks up.
    let theirs = changed("theirs");
    let mut payload = serde_json::to_value(&theirs).unwrap();
    payload["_axl_origin"] = "another-replica".into();
    scope
        .store()
        .insert_outbox(theirs.name(), None, &payload, scope.clock().now())
        .await
        .unwrap();
    assert!(
        eventually(Duration::from_secs(5), || all.seen().contains(&theirs)).await,
        "the relayed event reached `All`"
    );
    assert!(all.seen().contains(&changed("mine")));
    assert_eq!(
        local.seen(),
        vec![changed("mine")],
        "`Local` hears only its own"
    );
    running.shutdown().await;
}

#[tokio::test]
async fn a_lagging_subscriber_resyncs_and_does_not_slow_another() {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let slow = Arc::new(Recorder::gated(gate.clone()));
    let fast = Arc::new(Recorder::default());
    let mut server = builder()
        .await
        .with_event_subscriber(SubscriberSpec::new("slow", Source::Local, slow.clone()))
        .with_event_subscriber(SubscriberSpec::new("fast", Source::Local, fast.clone()))
        .build()
        .unwrap();
    let running = server.start().await.unwrap();
    let scope = server.context().scopes()[0].clone();
    // More than the bus buffers per subscriber (1024) while `slow` is stuck on the first.
    let total = 1100;
    for i in 0..total {
        scope.publish(changed(&format!("k{i}"))).await.unwrap();
    }
    assert!(
        eventually(Duration::from_secs(5), || fast.seen().len() == total).await,
        "the fast subscriber heard every event while the slow one was stuck"
    );
    assert_eq!(slow.resyncs.load(Ordering::SeqCst), 0);
    gate.add_permits(total);
    assert!(
        eventually(Duration::from_secs(5), || slow
            .resyncs
            .load(Ordering::SeqCst)
            == 1)
        .await,
        "a lag calls resync once"
    );
    assert!(slow.seen().len() < total, "the lagged events were skipped");
    running.shutdown().await;
}

/// Fails its first resync, then succeeds.
struct FlakyResync {
    calls: AtomicUsize,
    /// `on_event` waits here, so the subscriber falls behind.
    gate: Arc<tokio::sync::Semaphore>,
}

#[async_trait::async_trait]
impl EventSubscriber for FlakyResync {
    async fn on_event(&self, _: &ScopeContext, _: &Event) -> Result<(), SubscriberError> {
        self.gate.acquire().await.unwrap().forget();
        Ok(())
    }

    async fn resync(&self, _: &ScopeContext) -> Result<(), SubscriberError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err("store unavailable".into());
        }
        Ok(())
    }
}

#[tokio::test]
async fn a_failed_resync_is_retried() {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let flaky = Arc::new(FlakyResync {
        calls: AtomicUsize::new(0),
        gate: gate.clone(),
    });
    let mut server = builder()
        .await
        .with_event_subscriber(SubscriberSpec::new("flaky", Source::All, flaky.clone()))
        .build()
        .unwrap();
    let running = server.start().await.unwrap();
    let scope = server.context().scopes()[0].clone();
    // More than the subscriber's buffer while it is stuck on the first: it lags.
    for i in 0..1100 {
        scope.publish(changed(&format!("k{i}"))).await.unwrap();
    }
    gate.add_permits(2000);
    assert!(
        eventually(Duration::from_secs(5), || flaky
            .calls
            .load(Ordering::SeqCst)
            >= 2)
        .await,
        "the failed resync was retried"
    );
    running.shutdown().await;
}
