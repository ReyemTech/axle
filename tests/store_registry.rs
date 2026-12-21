//! Registry persistence is scoped and shared by both SQL backends.
use axle::store::*;
use serde_json::json;
use std::sync::Arc;
use time::macros::datetime;

store_matrix!(
    registry_plumbing_round_trips,
    |store: Arc<dyn Store>| async move {
        let now = datetime!(2026-12-20 4:00 UTC);
        let snapshot_id = uuid::Uuid::new_v4();
        let blob = ConfigBlobWrite {
            sha: "sha256:abc".into(),
            content: b"{}".to_vec(),
            created_at: now,
        };
        store.put_config_blob(&blob).await.unwrap();
        let snapshot = ConfigSnapshotWrite {
            id: snapshot_id,
            project_id: None,
            source_id: None,
            commit_sha: "deadbeef".into(),
            path: "axle.toml".into(),
            blob_sha: Some(blob.sha.clone()),
            parsed_json: Some(json!({"x":1})),
            errors: json!([]),
            state: "valid".into(),
            created_at: now,
        };
        let got = store.put_config_snapshot(&snapshot).await.unwrap();
        assert_eq!(got.id, snapshot_id);
        store
            .put_snapshot_file(&SnapshotFileWrite {
                snapshot_id,
                path: "axle.toml".into(),
                blob_sha: blob.sha,
            })
            .await
            .unwrap();
        let pending = store
            .create_pending_change(&PendingChangeWrite {
                id: uuid::Uuid::new_v4(),
                kind: "config".into(),
                subject: "x".into(),
                from_value: None,
                to_value: Some(json!(1)),
                snapshot_id: Some(snapshot_id),
                created_at: now,
            })
            .await
            .unwrap();
        assert!(
            store
                .decide_pending_change(pending.id, "open", "owner", now)
                .await
                .is_err()
        );
        let decided = store
            .decide_pending_change(pending.id, "approved", "owner", now)
            .await
            .unwrap();
        assert_eq!(decided.state, "approved");
        let registry = store
            .put_extension_registry(&ExtensionRegistryWrite {
                id: uuid::Uuid::new_v4(),
                forge: "github".into(),
                host: "github.com".into(),
                repo: "owner/repo".into(),
                commit_sha: Some("deadbeef".into()),
                rev: None,
                state: "active".into(),
                now,
            })
            .await
            .unwrap();
        let refreshed = store
            .put_extension_registry(&ExtensionRegistryWrite {
                id: uuid::Uuid::new_v4(),
                forge: "github".into(),
                host: "github.com".into(),
                repo: "owner/repo".into(),
                commit_sha: Some("cafebabe".into()),
                rev: Some("v2".into()),
                state: "disabled".into(),
                now: now + time::Duration::seconds(5),
            })
            .await
            .unwrap();
        assert_eq!(refreshed.id, registry.id);
        assert_eq!(refreshed.created_at, now);
        assert_eq!(refreshed.updated_at, now + time::Duration::seconds(5));
        assert_eq!(refreshed.commit_sha.as_deref(), Some("cafebabe"));
        assert_eq!(refreshed.state, "disabled");
        assert_eq!(refreshed.rev.as_deref(), Some("v2"));
        store
            .put_extension_approval(&ExtensionApprovalWrite {
                project_id: uuid::Uuid::new_v4(),
                registry_id: registry.id,
                name: "sample".into(),
                version: "1.0.0".into(),
                checksum: "sha256:abc".into(),
                permissions: json!([]),
                mode: "shadow".into(),
                state: "approved".into(),
                now,
            })
            .await
            .unwrap();
        store
            .append_extension_audit(&ExtensionAuditWrite {
                id: uuid::Uuid::new_v4(),
                project_id: None,
                registry_id: Some(registry.id),
                extension_name: Some("sample".into()),
                action: "approved".into(),
                outcome: Some("ok".into()),
                actor: Some("owner".into()),
                created_at: now,
            })
            .await
            .unwrap();
    }
);

store_matrix!(registries_list_and_latest_valid_snapshot, |store: Arc<
    dyn Store,
>| async move {
    let now = datetime!(2026-12-21 9:00 UTC);
    assert!(store.list_extension_registries().await.unwrap().is_empty());
    let mut ids = Vec::new();
    for (i, repo) in ["b/second", "a/first"].iter().enumerate() {
        let r = store
            .put_extension_registry(&ExtensionRegistryWrite {
                id: uuid::Uuid::new_v4(),
                forge: "github".into(),
                host: "github.com".into(),
                repo: (*repo).into(),
                commit_sha: None,
                rev: None,
                state: "active".into(),
                now: now + time::Duration::seconds(i as i64),
            })
            .await
            .unwrap();
        ids.push(r.id);
    }
    let listed = store.list_extension_registries().await.unwrap();
    assert_eq!(
        listed.iter().map(|r| r.id).collect::<Vec<_>>(),
        ids,
        "oldest first"
    );
    let source = ids[0];
    assert!(
        store
            .latest_config_snapshot(source, "c2")
            .await
            .unwrap()
            .is_none()
    );
    let snap = |commit: &str, state: &str, at| ConfigSnapshotWrite {
        id: uuid::Uuid::new_v4(),
        project_id: None,
        source_id: Some(source),
        commit_sha: commit.into(),
        path: "axle-registry.toml".into(),
        blob_sha: None,
        parsed_json: Some(json!({"entries": []})),
        errors: json!([]),
        state: state.into(),
        created_at: at,
    };
    store
        .put_config_snapshot(&snap("c2", "valid", now))
        .await
        .unwrap();
    let newest = store
        .put_config_snapshot(&snap("c2", "valid", now + time::Duration::seconds(1)))
        .await
        .unwrap();
    store
        .put_config_snapshot(&snap("c1", "valid", now + time::Duration::seconds(2)))
        .await
        .unwrap();
    store
        .put_config_snapshot(&snap("c3", "invalid", now + time::Duration::seconds(3)))
        .await
        .unwrap();
    let at = |commit: &'static str| {
        let store = store.clone();
        async move { store.latest_config_snapshot(source, commit).await.unwrap() }
    };
    assert_eq!(
        at("c2").await,
        Some(newest.clone()),
        "newest at that commit"
    );
    assert_eq!(at("c1").await.unwrap().commit_sha, "c1");
    assert!(at("c3").await.is_none(), "an invalid read is never used");
    let history = store.config_snapshots_for_source(source, 10).await.unwrap();
    assert_eq!(
        history
            .iter()
            .map(|s| s.commit_sha.as_str())
            .collect::<Vec<_>>(),
        vec!["c1", "c2", "c2"],
        "valid reads, newest first"
    );
    assert_eq!(history[1], newest);
    assert_eq!(
        store
            .config_snapshots_for_source(source, 1)
            .await
            .unwrap()
            .len(),
        1,
        "bounded"
    );
    assert!(
        store
            .latest_config_snapshot(ids[1], "c2")
            .await
            .unwrap()
            .is_none()
    );

    // A refresh moves the commit and keeps the state; a removed registry is not moved.
    let later = now + time::Duration::seconds(9);
    let put = |commit: &str, state: &str| ExtensionRegistryWrite {
        id: source,
        forge: "github".into(),
        host: "github.com".into(),
        repo: "b/second".into(),
        commit_sha: Some(commit.into()),
        rev: Some("v1".into()),
        state: state.into(),
        now,
    };
    store
        .put_extension_registry(&put("c2", "disabled"))
        .await
        .unwrap();
    let moved = store
        .update_extension_registry(source, Some("c4"), None, later)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            moved.commit_sha.as_deref(),
            moved.state.as_str(),
            moved.updated_at
        ),
        (Some("c4"), "disabled", later)
    );
    assert_eq!(moved, store.list_extension_registries().await.unwrap()[0]);
    // A state change keeps the commit.
    let switched = store
        .update_extension_registry(source, None, Some("active"), later)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            switched.commit_sha.as_deref(),
            switched.state.as_str(),
            switched.rev.as_deref()
        ),
        (Some("c4"), "active", Some("v1"))
    );
    store
        .put_extension_registry(&put("c4", "removed"))
        .await
        .unwrap();
    assert!(
        store
            .update_extension_registry(source, Some("c5"), None, later)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .update_extension_registry(uuid::Uuid::new_v4(), Some("c5"), None, later)
            .await
            .unwrap()
            .is_none()
    );
});
