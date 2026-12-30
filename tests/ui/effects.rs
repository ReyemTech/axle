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

/// Queues one effect per `(kind, key)` and lets each reach its attempt limit.
async fn dead_effects(app: &App, effects: &[(&str, &str)]) -> Vec<uuid::Uuid> {
    let now = app.clock.now();
    let mut ids = Vec::new();
    for (kind, key) in effects {
        let effect = NewQueuedEffect {
            id: uuid::Uuid::now_v7(),
            kind: (*kind).into(),
            effect_key: (*key).into(),
            payload_ref: format!("engine-send:{key}"),
            max_attempts: 1,
            next_attempt_at: now,
            created_at: now,
        };
        app.state.store.enqueue_effect(&effect).await.unwrap();
        ids.push(effect.id);
    }
    let claimed = app
        .state
        .store
        .claim_effects(EffectClaim {
            now,
            lease: time::Duration::seconds(5),
            limit: 10,
        })
        .await
        .unwrap();
    for claimed in claimed {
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
    }
    ids
}

#[tokio::test]
async fn manual_send_shows_reason_not_retry() {
    let app = app().await;
    let cookie = app.login().await;
    let ids = dead_effects(
        &app,
        &[
            ("engine_send", "manual:k1"),
            ("engine_send", "ci_note:acme/web#1@abc"),
        ],
    )
    .await;
    let page = app.get("/ui/effects", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let row = Selector::parse(&format!("#effect-{}", ids[0])).unwrap();
    let manual = page
        .html()
        .select(&row)
        .next()
        .expect("manual row")
        .text()
        .collect::<String>();
    assert!(
        manual.contains("one-shot manual send: press the action again instead"),
        "{manual}"
    );
    assert!(
        page.attrs(&format!("#effect-{} form", ids[0]), "action")
            .is_empty(),
        "{}",
        page.body
    );
    assert_eq!(
        page.attrs(&format!("#effect-{} form", ids[1]), "action"),
        vec![format!("/ui/effects/{}/retry", ids[1])],
        "{}",
        page.body
    );
}

#[tokio::test]
async fn manual_send_retry_post_is_refused() {
    let app = app().await;
    let cookie = app.login().await;
    let ids = dead_effects(&app, &[("engine_send", "manual:k1")]).await;
    let page = app.get("/ui/effects", Some(&cookie)).await;
    let csrf = csrf_of(&page);
    let retried = app
        .post_form(
            &format!("/ui/effects/{}/retry", ids[0]),
            Some(&cookie),
            &format!("csrf={csrf}"),
        )
        .await;
    assert_eq!(retried.status, StatusCode::CONFLICT, "{}", retried.body);
    assert!(
        retried.body.contains("its kind cannot be retried"),
        "{}",
        retried.body
    );
    let rows = app
        .state
        .store
        .list_stuck_effects(axle::store::StuckEffectsQuery {
            now: app.clock.now() + time::Duration::seconds(1),
            limit: 10,
        })
        .await
        .unwrap();
    assert!(
        rows.iter()
            .any(|row| row.id == ids[0] && row.state == "dead")
    );
}
