//! Source subscriptions have identical scoped semantics in both stores.
use std::sync::Arc;

use axle::service::sources::{SourceContents, layout::LayoutContents, request_install_approval};
use axle::store::{AgentSourceWrite, Store};
use serde_json::json;

store_matrix!(
    one_source_per_repo_and_widen,
    |store: Arc<dyn Store>| async move {
        let now = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let first = AgentSourceWrite {
            id: uuid::Uuid::now_v7(),
            repo: "acme/skills".into(),
            path: "".into(),
            reference: "main".into(),
            revision: "abc123".into(),
            policy: "review".into(),
            mode: "serve".into(),
            applies_to: json!(["project-one"]),
            audience: json!([]),
            live_commit: None,
            seen_commit: Some("abc123".into()),
            now,
        };
        let saved = store.put_source(&first).await.unwrap();
        assert_eq!(saved.repo, "acme/skills");
        assert_eq!(store.list_sources().await.unwrap().len(), 1);

        let mut update = first.clone();
        update.id = uuid::Uuid::now_v7();
        update.applies_to = json!(["project-two"]);
        update.revision = "def456".into();
        let updated = store.put_source(&update).await.unwrap();
        assert_eq!(updated.id, saved.id);
        assert_eq!(updated.applies_to, json!(["project-one", "project-two"]));
        assert_eq!(store.list_sources().await.unwrap().len(), 1);

        store.remove_source(saved.id).await.unwrap();
        assert!(store.list_sources().await.unwrap().is_empty());
    }
);

store_matrix!(
    empty_source_applicability_upsert_stays_empty,
    |store: Arc<dyn Store>| async move {
        let now = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let source = AgentSourceWrite {
            id: uuid::Uuid::now_v7(),
            repo: "acme/empty-scope".into(),
            path: "".into(),
            reference: "main".into(),
            revision: "0123456789012345678901234567890123456789".into(),
            policy: "review".into(),
            mode: "serve".into(),
            applies_to: json!([]),
            audience: json!([]),
            live_commit: None,
            seen_commit: None,
            now,
        };
        store.put_source(&source).await.unwrap();
        let mut update = source.clone();
        update.id = uuid::Uuid::now_v7();
        assert_eq!(
            store.put_source(&update).await.unwrap().applies_to,
            json!([])
        );
    }
);

store_matrix!(builtin_approval_is_deduped_after_decision, |store: Arc<
    dyn Store,
>| async move {
    let now = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
    let source = store
        .put_source(&AgentSourceWrite {
            id: uuid::Uuid::now_v7(),
            repo: "ReyemTech/axle-plugins".into(),
            path: "".into(),
            reference: "main".into(),
            revision: "0123456789012345678901234567890123456789".into(),
            policy: "review".into(),
            mode: "auto".into(),
            applies_to: json!("all"),
            audience: json!([]),
            live_commit: None,
            seen_commit: None,
            now,
        })
        .await
        .unwrap();
    let contents = LayoutContents {
        contents: SourceContents {
            requires_install_approval: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let first = request_install_approval(&*store, &source, &source.revision, &contents, now)
        .await
        .unwrap();
    let repeated = request_install_approval(&*store, &source, &source.revision, &contents, now)
        .await
        .unwrap();
    assert_eq!(first.id, repeated.id);
    store
        .decide_pending_change(first.id, "approved", "owner", now)
        .await
        .unwrap();
    let after_approval =
        request_install_approval(&*store, &source, &source.revision, &contents, now)
            .await
            .unwrap();
    assert_eq!(first.id, after_approval.id);
    assert_eq!(after_approval.state, "approved");
});
