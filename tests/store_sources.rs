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
            origin: None,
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
            origin: None,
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
            origin: None,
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

store_matrix!(
    source_disables_are_per_project_and_idempotent,
    |store: Arc<dyn Store>| async move {
        use axle::service::identity::{IdentityInput, IdentityService};
        let clock = axle::clock::TestClock::new(time::macros::datetime!(2026-12-24 9:00 UTC));
        let mut projects = vec![];
        for key in ["github.com/acme/web", "github.com/acme/api"] {
            let resolved = IdentityService::resolve(
                &*store,
                &clock,
                IdentityInput {
                    project_key: Some(key.into()),
                    folder: None,
                    host: "mac".into(),
                    harness: "claude-code".into(),
                    session: axle::domain::SessionId::new(),
                    token: crate::common::token(&*store).await,
                },
            )
            .await
            .unwrap();
            projects.push(resolved.project.unwrap().id.as_uuid());
        }
        let (web, api) = (projects[0], projects[1]);
        let now = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        store
            .set_source_disable(web, "source", "acme/skills", true, now)
            .await
            .unwrap();
        // A repeat changes nothing.
        store
            .set_source_disable(web, "source", "acme/skills", true, now)
            .await
            .unwrap();
        store
            .set_source_disable(web, "skill", "review", true, now)
            .await
            .unwrap();
        let listed = store.source_disables(web).await.unwrap();
        assert_eq!(
            listed
                .iter()
                .map(|d| (d.kind.as_str(), d.target.as_str()))
                .collect::<Vec<_>>(),
            [("skill", "review"), ("source", "acme/skills")]
        );
        assert_eq!(listed[0].project_id, web);
        assert_eq!(listed[0].created_at, now);
        assert!(store.source_disables(api).await.unwrap().is_empty());

        store
            .set_source_disable(web, "source", "acme/skills", false, now)
            .await
            .unwrap();
        store
            .set_source_disable(web, "source", "acme/skills", false, now)
            .await
            .unwrap();
        let left = store.source_disables(web).await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].target, "review");
    }
);

store_matrix!(
    update_approval_lists_contents_changes_first,
    |store: Arc<dyn Store>| async move {
        use axle::service::sources::layout::inspect_layout;
        let now = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let old_commit = "1111111111111111111111111111111111111111";
        let new_commit = "2222222222222222222222222222222222222222";
        let mut write = AgentSourceWrite {
            id: uuid::Uuid::now_v7(),
            repo: "acme/plugin".into(),
            path: "".into(),
            reference: "main".into(),
            revision: old_commit.into(),
            policy: "review".into(),
            mode: "auto".into(),
            applies_to: json!("all"),
            audience: json!([]),
            live_commit: None,
            seen_commit: None,
            origin: None,
            now,
        };
        let source = store.put_source(&write).await.unwrap();
        let first = inspect_layout([("bin/old".to_owned(), b"x".to_vec())]);
        let decided = request_install_approval(&*store, &source, old_commit, &first, now)
            .await
            .unwrap();
        assert_eq!(
            decided.to_value.as_ref().unwrap()["inventory"][0]["name"],
            "old"
        );
        assert!(decided.to_value.as_ref().unwrap()["changes"].is_null());
        store
            .decide_pending_change(decided.id, "approved", "owner", now)
            .await
            .unwrap();

        store.remove_source(source.id).await.unwrap();
        write.live_commit = Some(old_commit.into());
        write.revision = new_commit.into();
        let source = store.put_source(&write).await.unwrap();
        let next = inspect_layout([("bin/new".to_owned(), b"x".to_vec())]);
        let update = request_install_approval(&*store, &source, new_commit, &next, now)
            .await
            .unwrap();
        let changes = &update.to_value.as_ref().unwrap()["changes"];
        assert_eq!(changes["from"], old_commit);
        assert_eq!(changes["added"][0]["name"], "new");
        assert_eq!(changes["removed"][0]["name"], "old");
    }
);
