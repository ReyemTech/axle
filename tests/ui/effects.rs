use super::*;
use axle::clock::Clock;
use axle::store::{EffectClaim, EffectSettlement, NewQueuedEffect};

#[tokio::test]
async fn effects_view_lists_dead_effects_and_manual_retry_reopens_them() {
    let app = app().await;
    let cookie = app.login().await;
    let now = app.clock.now();
    let effect = NewQueuedEffect {
        id: uuid::Uuid::now_v7(),
        kind: "test.delivery".into(),
        effect_key: "pr:acme/web#1".into(),
        payload_ref: "engine-send:1".into(),
        max_attempts: 1,
        next_attempt_at: now,
        created_at: now,
    };
    app.state.store.enqueue_effect(&effect).await.unwrap();
    let claimed = app
        .state
        .store
        .claim_effects(EffectClaim {
            now,
            lease: time::Duration::seconds(5),
            limit: 1,
        })
        .await
        .unwrap()
        .pop()
        .unwrap();
    app.state
        .store
        .settle_effect(&EffectSettlement {
            id: claimed.id,
            lease_token: claimed.lease_token.unwrap(),
            now: now + time::Duration::seconds(1),
            next_attempt_at: Some(now + time::Duration::seconds(1)),
            error_class: Some("temporary".into()),
        })
        .await
        .unwrap();

    let page = app.get("/ui/effects", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("test.delivery"), "{}", page.body);
    assert!(page.body.contains("pr:acme/web#1"), "{}", page.body);
    assert!(page.body.contains("Retry"), "{}", page.body);
    let csrf = page
        .attrs("input[name='csrf']", "value")
        .into_iter()
        .next()
        .expect("CSRF field on manual retry form");
    let retried = app
        .post_form(
            &format!("/ui/effects/{}/retry", effect.id),
            Some(&cookie),
            &format!("csrf={csrf}"),
        )
        .await;
    assert_eq!(retried.status, StatusCode::SEE_OTHER, "{}", retried.body);
    assert_eq!(retried.location.as_deref(), Some("/ui/effects"));
}
