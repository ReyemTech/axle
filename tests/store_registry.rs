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
                clears_pin: true,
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

store_matrix!(
    publish_registry_read_is_one_guarded_transaction,
    |store: Arc<dyn Store>| async move {
        let now = datetime!(2026-12-21 9:00 UTC);
        let read = |id: uuid::Uuid, commit: &str, sum: &str, refresh: bool, history: u32| {
            RegistryReadWrite {
                registry: ExtensionRegistryWrite {
                    id,
                    forge: "github".into(),
                    host: "github.com".into(),
                    repo: "acme/registry".into(),
                    commit_sha: Some(commit.into()),
                    rev: Some("v1".into()),
                    state: "active".into(),
                    now,
                },
                refresh,
                blob: ConfigBlobWrite {
                    sha: format!("sha256:{commit}"),
                    content: commit.as_bytes().to_vec(),
                    created_at: now,
                },
                snapshot_id: uuid::Uuid::new_v4(),
                path: "axle-registry.toml".into(),
                parsed_json: json!({"entries": [
                    {"name": "acme.x", "version": "1", "checksum": sum}
                ]}),
                history,
            }
        };
        // A refresh of an unknown registry writes nothing.
        let first = uuid::Uuid::new_v4();
        assert_eq!(
            store
                .publish_registry_read(&read(first, "c0", "s1", true, 10))
                .await
                .unwrap(),
            RegistryReadOutcome::NotFound
        );
        let RegistryReadOutcome::Published(r) = store
            .publish_registry_read(&read(first, "c1", "s1", false, 10))
            .await
            .unwrap()
        else {
            panic!("published")
        };
        assert_eq!((r.id, r.rev.as_deref()), (first, Some("v1")));
        assert!(
            store
                .latest_config_snapshot(first, "c1")
                .await
                .unwrap()
                .is_some()
        );
        // Another provisional id lands on the existing row, and its read with it.
        let RegistryReadOutcome::Published(r) = store
            .publish_registry_read(&read(uuid::Uuid::new_v4(), "c2", "s1", false, 10))
            .await
            .unwrap()
        else {
            panic!("published")
        };
        assert_eq!(r.id, first);
        assert!(
            store
                .latest_config_snapshot(first, "c2")
                .await
                .unwrap()
                .is_some()
        );
        // The same version with another checksum is refused, and nothing is written.
        assert_eq!(
            store
                .publish_registry_read(&read(first, "c3", "s2", true, 10))
                .await
                .unwrap(),
            RegistryReadOutcome::ChecksumChanged(vec!["acme.x 1".into()])
        );
        assert!(
            store
                .latest_config_snapshot(first, "c3")
                .await
                .unwrap()
                .is_none()
        );
        let listed = store.list_extension_registries().await.unwrap();
        assert_eq!(listed[0].commit_sha.as_deref(), Some("c2"));
        // A refresh keeps the revision and the state; the history is bounded.
        store
            .update_extension_registry(first, None, Some("disabled"), now)
            .await
            .unwrap();
        let RegistryReadOutcome::Published(r) = store
            .publish_registry_read(&read(first, "c4", "s2", true, 0))
            .await
            .unwrap()
        else {
            panic!("published")
        };
        assert_eq!(
            (r.commit_sha.as_deref(), r.rev.as_deref(), r.state.as_str()),
            (Some("c4"), Some("v1"), "disabled")
        );
        // A refresh that read another revision than the row now has moves nothing.
        let mut stale = read(first, "c9", "s2", true, 0);
        stale.registry.rev = Some("v0".into());
        assert_eq!(
            store.publish_registry_read(&stale).await.unwrap(),
            RegistryReadOutcome::Superseded
        );
        assert_eq!(
            store.list_extension_registries().await.unwrap()[0]
                .commit_sha
                .as_deref(),
            Some("c4")
        );
        store
            .update_extension_registry(first, None, Some("removed"), now)
            .await
            .unwrap();
        assert_eq!(
            store
                .publish_registry_read(&read(first, "c5", "s2", true, 0))
                .await
                .unwrap(),
            RegistryReadOutcome::NotFound
        );
    }
);

// A proxied MCP extension's tool list: the first hash after approval pins, the same hash
// passes, a different one stops it; only a new approval clears the pin.
store_matrix!(
    extension_tools_pin_then_stop,
    |store: Arc<dyn Store>| async move {
        let now = datetime!(2026-12-21 23:00 UTC);
        let registry = store
            .put_extension_registry(&ExtensionRegistryWrite {
                id: uuid::Uuid::new_v4(),
                forge: "github".into(),
                host: "github.com".into(),
                repo: "acme/tools".into(),
                commit_sha: Some("deadbeef".into()),
                rev: None,
                state: "active".into(),
                now,
            })
            .await
            .unwrap();
        let key = ExtensionKey {
            project_id: uuid::Uuid::new_v4(),
            registry_id: registry.id,
            name: "acme.tools".into(),
            version: "1.0.0".into(),
            checksum: "sha256:abc".into(),
        };
        let approve = |clears_pin: bool, state: &str| ExtensionApprovalWrite {
            project_id: key.project_id,
            registry_id: key.registry_id,
            name: key.name.clone(),
            version: key.version.clone(),
            checksum: key.checksum.clone(),
            permissions: json!(["net:mcp.acme.dev"]),
            mode: "live".into(),
            state: state.into(),
            now,
            clears_pin,
        };
        // Not approved: nothing to pin.
        assert_eq!(
            store.pin_extension_tools(&key, "h1", now).await.unwrap(),
            None
        );
        store
            .put_extension_approval(&approve(true, "enabled"))
            .await
            .unwrap();
        let other = ExtensionKey {
            checksum: "sha256:other".into(),
            ..key.clone()
        };
        assert_eq!(
            store.pin_extension_tools(&other, "h1", now).await.unwrap(),
            None
        );
        assert_eq!(
            store
                .pin_extension_tools(&key, "h1", now)
                .await
                .unwrap()
                .as_deref(),
            Some("enabled")
        );
        assert_eq!(
            store
                .pin_extension_tools(&key, "h1", now)
                .await
                .unwrap()
                .as_deref(),
            Some("enabled")
        );
        let got = store.extension_approvals(key.project_id).await.unwrap();
        assert_eq!(got[0].tools_hash.as_deref(), Some("h1"));
        // State-only writes (the switch, a config enable or disable) keep the stored pin,
        // even one made after they read the approval.
        for state in ["disabled", "enabled"] {
            store
                .put_extension_approval(&approve(false, state))
                .await
                .unwrap();
            let got = store.extension_approvals(key.project_id).await.unwrap();
            assert_eq!(
                (got[0].state.as_str(), got[0].tools_hash.as_deref()),
                (state, Some("h1"))
            );
        }
        assert_eq!(
            store
                .pin_extension_tools(&key, "h2", now)
                .await
                .unwrap()
                .as_deref(),
            Some("stopped")
        );
        let got = store.extension_approvals(key.project_id).await.unwrap();
        assert_eq!(
            (got[0].state.as_str(), got[0].tools_hash.as_deref()),
            ("stopped", Some("h1"))
        );
        // Stopped stays stopped.
        assert_eq!(
            store.pin_extension_tools(&key, "h1", now).await.unwrap(),
            None
        );
        // A switch that keeps the pin does not accept the new list.
        store
            .put_extension_approval(&approve(false, "enabled"))
            .await
            .unwrap();
        assert_eq!(
            store
                .pin_extension_tools(&key, "h2", now)
                .await
                .unwrap()
                .as_deref(),
            Some("stopped")
        );
        // A new approval clears the pin.
        store
            .put_extension_approval(&approve(true, "enabled"))
            .await
            .unwrap();
        assert_eq!(
            store
                .pin_extension_tools(&key, "h2", now)
                .await
                .unwrap()
                .as_deref(),
            Some("enabled")
        );
    }
);

store_matrix!(
    registry_review_is_refused_when_the_live_layers_changed,
    |store: Arc<dyn Store>| async move {
        let now = datetime!(2026-12-20 4:00 UTC);
        let at = |s: i64| now + time::Duration::seconds(s);
        let snapshot = |project_id: Option<uuid::Uuid>, created_at| ConfigSnapshotWrite {
            id: uuid::Uuid::now_v7(),
            project_id,
            source_id: None,
            commit_sha: "deadbeef".into(),
            path: if project_id.is_some() {
                ".axle/config.toml"
            } else {
                "axle.toml"
            }
            .into(),
            blob_sha: None,
            parsed_json: Some(json!({"registries": [{"repo": "acme/registry"}]})),
            errors: json!([]),
            state: "applied".into(),
            created_at,
        };
        let applied = |x: ConfigSnapshotWrite, replaces: Option<uuid::Uuid>| {
            let store = store.clone();
            async move {
                store
                    .apply_config_snapshot(&x, replaces, None, &[], None)
                    .await
                    .unwrap()
                    .expect("applied")
                    .id
            }
        };
        let p = store
            .upsert_project("github.com/acme/web", "web", now)
            .await
            .unwrap()
            .id
            .as_uuid();
        let q = store
            .upsert_project("github.com/acme/api", "api", now)
            .await
            .unwrap()
            .id
            .as_uuid();
        let registry = store
            .put_extension_registry(&ExtensionRegistryWrite {
                id: uuid::Uuid::now_v7(),
                forge: "github".into(),
                host: "github.com".into(),
                repo: "acme/registry".into(),
                commit_sha: Some("deadbeef".into()),
                rev: None,
                state: "active".into(),
                now,
            })
            .await
            .unwrap();
        let workspace = applied(snapshot(None, at(0)), None).await;
        let project = applied(snapshot(Some(p), at(0)), None).await;
        let pending = store
            .create_pending_change(&PendingChangeWrite {
                id: uuid::Uuid::now_v7(),
                kind: "registry_subscription".into(),
                subject: "workspace/registry".into(),
                from_value: Some(json!([{"repo": "acme/registry"}])),
                to_value: Some(json!([])),
                snapshot_id: None,
                created_at: now,
            })
            .await
            .unwrap();
        // The workspace file drops the registry; the review read `live_layers` and found no
        // other layer declaring it, so it removes the registry.
        let review = |live_layers: Vec<uuid::Uuid>| RegistryConfigReviewWrite {
            pending_id: pending.id,
            actor: "owner".into(),
            now: at(10),
            snapshot: ConfigSnapshotWrite {
                parsed_json: Some(json!({"registries": []})),
                ..snapshot(None, at(10))
            },
            replaces: workspace,
            live_layers,
            reads: vec![],
            removals: vec![registry.id],
            audits: vec![],
        };
        let state = || {
            let store = store.clone();
            async move {
                store
                    .list_extension_registries()
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|r| r.id == registry.id)
                    .unwrap()
                    .state
            }
        };

        // (a) Another layer's live snapshot was replaced since the review read it.
        let read = vec![workspace, project];
        let project = applied(snapshot(Some(p), at(1)), Some(project)).await;
        assert!(
            store
                .approve_registry_config_change(&review(read))
                .await
                .is_err()
        );
        assert_eq!(state().await, "active");

        // (b) A new layer that declares the registry was added since.
        let read = vec![workspace, project];
        let added = applied(snapshot(Some(q), at(2)), None).await;
        assert!(
            store
                .approve_registry_config_change(&review(read))
                .await
                .is_err()
        );
        assert_eq!(state().await, "active");

        // (c) The layers are the ones the review read: it applies.
        store
            .approve_registry_config_change(&review(vec![added, workspace, project]))
            .await
            .unwrap();
        assert_eq!(state().await, "removed");
        let live = store.live_config_snapshots().await.unwrap();
        assert!(!live.iter().any(|s| s.id == workspace));
        assert_eq!(live.len(), 3);
    }
);

// A registry's sealed signing secret: unset at first, replaced by a set, kept by a
// re-add, and not written once the registry is removed.
store_matrix!(registry_signing_secret_round_trip, |store: Arc<
    dyn Store,
>| async move {
    let now = datetime!(2026-12-22 12:00 UTC);
    let write = ExtensionRegistryWrite {
        id: uuid::Uuid::new_v4(),
        forge: "github".into(),
        host: "github.com".into(),
        repo: "acme/remote".into(),
        commit_sha: Some("deadbeef".into()),
        rev: None,
        state: "active".into(),
        now,
    };
    let registry = store.put_extension_registry(&write).await.unwrap();
    assert_eq!(store.registry_secret(registry.id).await.unwrap(), None);
    assert!(
        store
            .set_registry_secret(registry.id, b"sealed-1", now)
            .await
            .unwrap()
    );
    assert!(
        store
            .set_registry_secret(registry.id, b"sealed-2", now)
            .await
            .unwrap()
    );
    store.put_extension_registry(&write).await.unwrap();
    assert_eq!(
        store.registry_secret(registry.id).await.unwrap().as_deref(),
        Some(&b"sealed-2"[..])
    );
    assert_eq!(
        store.registry_secret(uuid::Uuid::new_v4()).await.unwrap(),
        None
    );
    store
        .update_extension_registry(registry.id, None, Some("removed"), now)
        .await
        .unwrap();
    assert!(
        !store
            .set_registry_secret(registry.id, b"sealed-3", now)
            .await
            .unwrap()
    );
});

const SINK_T0: time::OffsetDateTime = datetime!(2026-12-23 1:00 UTC);

/// A registry and an `enabled` approval of `acme.hook` for a new project.
async fn sink_setup(store: &Arc<dyn Store>) -> (uuid::Uuid, uuid::Uuid) {
    let registry = store
        .put_extension_registry(&ExtensionRegistryWrite {
            id: uuid::Uuid::new_v4(),
            forge: "github".into(),
            host: "github.com".into(),
            repo: "acme/sinks".into(),
            commit_sha: Some("c1".into()),
            rev: None,
            state: "active".into(),
            now: SINK_T0,
        })
        .await
        .unwrap();
    let project = uuid::Uuid::new_v4();
    store
        .put_extension_approval(&ExtensionApprovalWrite {
            project_id: project,
            registry_id: registry.id,
            name: "acme.hook".into(),
            version: "1".into(),
            checksum: "sha256:a".into(),
            permissions: json!(["net:hooks.acme.dev"]),
            mode: "live".into(),
            state: "enabled".into(),
            now: SINK_T0,
            clears_pin: true,
        })
        .await
        .unwrap();
    (project, registry.id)
}

fn sink_claim(
    project: uuid::Uuid,
    registry: uuid::Uuid,
    holder: &str,
    now: time::OffsetDateTime,
) -> EventSinkClaim {
    EventSinkClaim {
        project_id: project,
        registry_id: registry,
        name: "acme.hook".into(),
        start_after: SINK_T0,
        holder: holder.into(),
        until: now + time::Duration::minutes(2),
        now,
    }
}

fn sink_settle(
    project: uuid::Uuid,
    registry: uuid::Uuid,
    holder: &str,
    lease_token: uuid::Uuid,
) -> EventSinkSettle {
    EventSinkSettle {
        project_id: project,
        registry_id: registry,
        name: "acme.hook".into(),
        holder: holder.into(),
        lease_token,
        cursor_seq: 0,
        failures: 0,
        next_attempt_at: None,
        last_error: None,
        delivered_at: None,
        stop: None,
        audit: None,
        now: SINK_T0,
    }
}

store_matrix!(
    event_sink_claim_creates_at_the_start_cursor,
    |store: Arc<dyn Store>| async move {
        let (project, registry) = sink_setup(&store).await;
        assert!(store.event_sinks().await.unwrap().is_empty());
        // Two events before the approval (`start_after`), one after.
        let at = |m: i64| SINK_T0 + time::Duration::minutes(m);
        store
            .insert_outbox("ProjectsChanged", None, &json!({"changed": 1}), at(-2))
            .await
            .unwrap();
        let before = store
            .insert_outbox("ProjectsChanged", None, &json!({"changed": 1}), at(-1))
            .await
            .unwrap();
        store
            .insert_outbox("ProjectsChanged", None, &json!({"changed": 1}), at(1))
            .await
            .unwrap();
        let row = store
            .claim_event_sink(&sink_claim(project, registry, "a", at(5)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!((row.cursor_seq, row.failures), (before, 0));
        assert_eq!(row.start_after, Some(SINK_T0));
        // With nothing since the approval, a new sink starts at the newest event.
        let none_since = EventSinkClaim {
            name: "acme.other".into(),
            start_after: at(10),
            ..sink_claim(project, registry, "a", at(10))
        };
        let row = store.claim_event_sink(&none_since).await.unwrap().unwrap();
        assert_eq!(row.cursor_seq, before + 1);
        assert_eq!(row.lease_holder.as_deref(), Some("a"));
        let mut done = sink_settle(project, registry, "a", row.lease_token.unwrap());
        done.name = "acme.other".into();
        done.cursor_seq = 44;
        done.delivered_at = Some(at(1));
        done.now = at(10);
        assert!(store.settle_event_sink(&done).await.unwrap());
        // An existing row keeps its cursor and its cutoff: the start applies only to a new
        // sink, not to a later approval ("Approve again").
        let row = store
            .claim_event_sink(&EventSinkClaim {
                name: "acme.other".into(),
                start_after: at(30),
                ..sink_claim(project, registry, "b", at(30))
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.cursor_seq, 44);
        assert_eq!(row.start_after, Some(at(10)));
        assert_eq!(row.last_delivered_at, Some(at(1)));
        let listed = store.event_sinks().await.unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].name, "acme.hook");
    }
);

store_matrix!(
    event_sink_claim_has_one_winner,
    |store: Arc<dyn Store>| async move {
        let (project, registry) = sink_setup(&store).await;
        let claim = |holder: &'static str, now| {
            let store = store.clone();
            async move {
                store
                    .claim_event_sink(&sink_claim(project, registry, holder, now))
                    .await
                    .unwrap()
            }
        };
        assert!(claim("a", SINK_T0).await.is_some());
        assert!(
            claim("b", SINK_T0 + time::Duration::seconds(30))
                .await
                .is_none()
        );
        // Once the lease ends, another worker takes it.
        assert!(
            claim("b", SINK_T0 + time::Duration::minutes(2))
                .await
                .is_some()
        );
    }
);

store_matrix!(event_sink_claim_waits_for_next_attempt, |store: Arc<
    dyn Store,
>| async move {
    let (project, registry) = sink_setup(&store).await;
    let claim = |holder: &'static str, now| {
        let store = store.clone();
        async move {
            store
                .claim_event_sink(&sink_claim(project, registry, holder, now))
                .await
                .unwrap()
        }
    };
    let first = claim("a", SINK_T0).await.unwrap();
    let mut failed = sink_settle(project, registry, "a", first.lease_token.unwrap());
    failed.failures = 1;
    failed.last_error = Some("timeout".into());
    failed.next_attempt_at = Some(SINK_T0 + time::Duration::minutes(1));
    assert!(store.settle_event_sink(&failed).await.unwrap());
    assert!(
        claim("b", SINK_T0 + time::Duration::seconds(59))
            .await
            .is_none()
    );
    let row = claim("b", SINK_T0 + time::Duration::minutes(1))
        .await
        .unwrap();
    assert_eq!(
        (row.failures, row.last_error.as_deref()),
        (1, Some("timeout"))
    );
});

store_matrix!(event_sink_settle_needs_the_lease, |store: Arc<
    dyn Store,
>| async move {
    let (project, registry) = sink_setup(&store).await;
    // No row at all, then a row held by another.
    assert!(
        !store
            .settle_event_sink(&sink_settle(project, registry, "a", uuid::Uuid::nil()))
            .await
            .unwrap()
    );
    let held = store
        .claim_event_sink(&sink_claim(project, registry, "a", SINK_T0))
        .await
        .unwrap()
        .unwrap();
    let reclaimed = store
        .claim_event_sink(&sink_claim(
            project,
            registry,
            "a",
            SINK_T0 + time::Duration::minutes(2),
        ))
        .await
        .unwrap()
        .unwrap();
    let mut stale = sink_settle(project, registry, "z", uuid::Uuid::now_v7());
    stale.cursor_seq = 9;
    stale.stop = Some(("1".into(), "sha256:a".into()));
    assert!(!store.settle_event_sink(&stale).await.unwrap());
    // A matching holder string cannot settle a lease after a reclaim; the queue token fences it.
    let mut expired = sink_settle(project, registry, "a", held.lease_token.unwrap());
    expired.cursor_seq = 8;
    assert!(!store.settle_event_sink(&expired).await.unwrap());
    assert_eq!(store.event_sinks().await.unwrap()[0].cursor_seq, 0);
    // Nothing of a refused settle lands: the approval is still enabled.
    assert_eq!(
        store.extension_approvals(project).await.unwrap()[0].state,
        "enabled"
    );
    // Only the current token can settle and free the lease.
    assert!(
        store
            .settle_event_sink(&sink_settle(
                project,
                registry,
                "a",
                reclaimed.lease_token.unwrap(),
            ))
            .await
            .unwrap()
    );
    assert!(store.event_sinks().await.unwrap()[0].lease_holder.is_none());
});

store_matrix!(
    event_sink_stop_sets_the_approval_and_audit_together,
    |store: Arc<dyn Store>| async move {
        let (project, registry) = sink_setup(&store).await;
        let all = store.all_extension_approvals().await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].project_id, project);
        let held = store
            .claim_event_sink(&sink_claim(project, registry, "a", SINK_T0))
            .await
            .unwrap()
            .unwrap();
        let mut stop = sink_settle(project, registry, "a", held.lease_token.unwrap());
        stop.last_error = Some("status".into());
        // A stop names the approved version and checksum; another checksum is left alone.
        stop.stop = Some(("1".into(), "sha256:a".into()));
        stop.audit = Some(ExtensionAuditWrite {
            id: uuid::Uuid::now_v7(),
            project_id: Some(project),
            registry_id: Some(registry),
            extension_name: Some("acme.hook".into()),
            action: "extension.stopped".into(),
            outcome: Some("sink_failed".into()),
            actor: Some("engine".into()),
            created_at: SINK_T0,
        });
        assert!(store.settle_event_sink(&stop).await.unwrap());
        assert_eq!(
            store.extension_approvals(project).await.unwrap()[0].state,
            "stopped"
        );
        let audit = store.extension_audit(10).await.unwrap();
        assert!(
            audit
                .iter()
                .any(|a| a.action == "extension.stopped"
                    && a.outcome.as_deref() == Some("sink_failed")),
            "{audit:?}"
        );
        assert_eq!(
            store.event_sinks().await.unwrap()[0].last_error.as_deref(),
            Some("status")
        );
        let stuck = store
            .list_stuck_effects(StuckEffectsQuery {
                now: SINK_T0 + time::Duration::minutes(1),
                limit: 100,
            })
            .await
            .unwrap();
        let dead = stuck
            .iter()
            .find(|effect| effect.kind == "event_sink")
            .expect("stopped sink is represented as a dead effect");
        assert_eq!(dead.state, "dead");
        assert!(
            !store
                .retry_dead_effect(dead.id, SINK_T0 + time::Duration::minutes(1))
                .await
                .unwrap()
        );
    }
);

store_matrix!(
    event_sink_exhausted_expired_lease_needs_reapproval,
    |store: Arc<dyn Store>| async move {
        let (project, registry) = sink_setup(&store).await;
        let mut now = SINK_T0;
        for failures in 1..=9 {
            let row = store
                .claim_event_sink(&sink_claim(project, registry, "worker", now))
                .await
                .unwrap()
                .expect("attempt before the cap is claimable");
            let mut settle = sink_settle(project, registry, "worker", row.lease_token.unwrap());
            settle.failures = failures;
            settle.last_error = Some("timeout".into());
            settle.next_attempt_at = Some(now + time::Duration::seconds(1));
            assert!(store.settle_event_sink(&settle).await.unwrap());
            now += time::Duration::seconds(2);
        }

        store
            .claim_event_sink(&sink_claim(project, registry, "crashed", now))
            .await
            .unwrap()
            .expect("the final attempt is claimable");
        let lease_end = now + time::Duration::minutes(2);
        // A fresh approval can arrive while the final worker lease is still active. The
        // expiry transition must retain that approval so the next poll can reopen the queue.
        store
            .put_extension_approval(&ExtensionApprovalWrite {
                project_id: project,
                registry_id: registry,
                name: "acme.hook".into(),
                version: "1".into(),
                checksum: "sha256:a".into(),
                permissions: json!(["net:hooks.acme.dev"]),
                mode: "live".into(),
                state: "enabled".into(),
                now: now + time::Duration::minutes(1),
                clears_pin: true,
            })
            .await
            .unwrap();
        let reapproved = store
            .claim_event_sink(&sink_claim(project, registry, "after-crash", lease_end))
            .await
            .unwrap()
            .expect("a later explicit approval reopens the queue at the preserved cursor");
        assert_eq!(reapproved.failures, 0);
    }
);

// The legacy `event_sinks` lease and retry columns are a mirror older pods write: a claim and
// its settle follow the effects queue whatever they hold, and the holder name fences nothing.
store_matrix_raw!(
    event_sink_legacy_columns_are_not_fences,
    |store: Arc<dyn Store>, raw: crate::common::RawDb| async move {
        let (project, registry) = sink_setup(&store).await;
        let held = store
            .claim_event_sink(&sink_claim(project, registry, "a", SINK_T0))
            .await
            .unwrap()
            .unwrap();
        raw.execute(&format!(
            "UPDATE event_sinks SET lease_holder = 'z', lease_until = '2000-01-01T00:00:00Z', \
             failures = 7, next_attempt_at = '2099-01-01T00:00:00Z' WHERE project_id = '{project}'"
        ))
        .await;
        let listed = &store.event_sinks().await.unwrap()[0];
        assert_eq!((listed.failures, listed.next_attempt_at), (0, None));
        assert_eq!(
            listed.lease_until,
            Some(SINK_T0 + time::Duration::minutes(2))
        );
        assert!(
            store
                .claim_event_sink(&sink_claim(
                    project,
                    registry,
                    "z",
                    SINK_T0 + time::Duration::seconds(30)
                ))
                .await
                .unwrap()
                .is_none(),
            "the queue's live lease holds"
        );
        let mut stale = sink_settle(project, registry, "a", uuid::Uuid::now_v7());
        stale.cursor_seq = 5;
        assert!(!store.settle_event_sink(&stale).await.unwrap());
        // The token settles, whatever holder name the mirror or the caller carries.
        let mut done = sink_settle(project, registry, "other", held.lease_token.unwrap());
        done.cursor_seq = 5;
        assert!(store.settle_event_sink(&done).await.unwrap());
        assert!(
            !store.settle_event_sink(&done).await.unwrap(),
            "it settles once"
        );
        assert_eq!(store.event_sinks().await.unwrap()[0].cursor_seq, 5);
    }
);
