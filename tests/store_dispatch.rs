use std::sync::Arc;

use axle::domain::{TaskId, TokenId};
use axle::store::{OperatorTaskDispatch, Store};

store_matrix!(
    operator_dispatch_request_is_scoped_and_race_safe,
    |store: Arc<dyn Store>| async move {
        let request = OperatorTaskDispatch {
            token: TokenId::new(),
            request_id: uuid::Uuid::now_v7(),
            task: TaskId::new(),
            payload: r#"{"type":"agent","agent":"a"}"#.into(),
            completed: false,
            created_at: time::OffsetDateTime::UNIX_EPOCH,
        };
        let (first, second) = tokio::join!(
            store.insert_operator_task_dispatch(&request),
            store.insert_operator_task_dispatch(&request),
        );
        assert_ne!(first.unwrap(), second.unwrap());
        let found = store
            .operator_task_dispatch(request.token, request.request_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found, request);
        store
            .complete_operator_task_dispatch(request.token, request.request_id)
            .await
            .unwrap();
        assert!(
            store
                .operator_task_dispatch(request.token, request.request_id)
                .await
                .unwrap()
                .unwrap()
                .completed
        );

        let mut changed = request.clone();
        changed.payload = r#"{"type":"agent","agent":"b"}"#.into();
        assert!(!store.insert_operator_task_dispatch(&changed).await.unwrap());
        assert_eq!(
            store
                .operator_task_dispatch(request.token, request.request_id)
                .await
                .unwrap(),
            Some(OperatorTaskDispatch {
                completed: true,
                ..request
            })
        );
    }
);

store_matrix!(operator_request_settles_pending_only, |store: Arc<
    dyn Store,
>| async move {
    let request = OperatorTaskDispatch {
        token: TokenId::new(),
        request_id: uuid::Uuid::now_v7(),
        task: TaskId::new(),
        payload: r#"{"merge":{}}"#.into(),
        completed: false,
        created_at: time::OffsetDateTime::UNIX_EPOCH,
    };
    let read = || store.operator_task_dispatch(request.token, request.request_id);
    // A refused request's reservation goes, so its id can be used again.
    assert!(store.insert_operator_task_dispatch(&request).await.unwrap());
    store
        .settle_operator_task_dispatch(request.token, request.request_id, None)
        .await
        .unwrap();
    assert_eq!(read().await.unwrap(), None);
    // An accepted one is completed with its answer, which a later settle leaves alone.
    assert!(store.insert_operator_task_dispatch(&request).await.unwrap());
    let done = r#"{"merge":{},"prs":[1]}"#;
    store
        .settle_operator_task_dispatch(request.token, request.request_id, Some(done))
        .await
        .unwrap();
    store
        .settle_operator_task_dispatch(request.token, request.request_id, None)
        .await
        .unwrap();
    let row = read().await.unwrap().unwrap();
    assert!(row.completed);
    assert_eq!(row.payload, done);
});

store_matrix!(operator_request_takeover_has_one_winner, |store: Arc<
    dyn Store,
>| async move {
    let t0 = time::OffsetDateTime::UNIX_EPOCH + time::Duration::days(1);
    let request = OperatorTaskDispatch {
        token: TokenId::new(),
        request_id: uuid::Uuid::now_v7(),
        task: TaskId::new(),
        payload: r#"{"merge":{}}"#.into(),
        completed: false,
        created_at: t0,
    };
    assert!(store.insert_operator_task_dispatch(&request).await.unwrap());
    // Two retries read the same abandoned reservation; the first takes it over.
    let (a, b) = (
        t0 + time::Duration::minutes(5),
        t0 + time::Duration::minutes(6),
    );
    assert!(
        store
            .take_over_operator_task_dispatch(request.token, request.request_id, t0, a)
            .await
            .unwrap()
    );
    // The second's takeover matches nothing now: it loses, and the winner's row stays.
    assert!(
        !store
            .take_over_operator_task_dispatch(request.token, request.request_id, t0, b)
            .await
            .unwrap()
    );
    let row = store
        .operator_task_dispatch(request.token, request.request_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((row.created_at, row.completed), (a, false));
    // A completed request is never taken over.
    store
        .settle_operator_task_dispatch(request.token, request.request_id, Some("{}"))
        .await
        .unwrap();
    assert!(
        !store
            .take_over_operator_task_dispatch(request.token, request.request_id, a, b)
            .await
            .unwrap()
    );
});

pg_scope_matrix!(operator_dispatch_id_isolated_between_scopes, |a: Arc<
    dyn Store,
>,
                                                                b: Arc<
    dyn Store,
>| async move {
    let request = OperatorTaskDispatch {
        token: TokenId::new(),
        request_id: uuid::Uuid::now_v7(),
        task: TaskId::new(),
        payload: r#"{"type":"agent","agent":"a"}"#.into(),
        completed: false,
        created_at: time::OffsetDateTime::UNIX_EPOCH,
    };
    assert!(a.insert_operator_task_dispatch(&request).await.unwrap());
    assert!(
        b.operator_task_dispatch(request.token, request.request_id)
            .await
            .unwrap()
            .is_none()
    );
});
