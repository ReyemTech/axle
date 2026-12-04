use super::*;
use axle::domain::{DeliverySignal, DeliveryVersion, SignalKind, SignalOutcome, SignalSource};
use axle::store::{DeliveryHook, SignalInsert};

pg_scope_matrix!(
    scope_isolation_signals,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let project = w.project();
        let version = DeliveryVersion {
            project_id: project,
            version: "v1.0.0".into(),
            commit_sha: Some("abc".into()),
            url: None,
            released_at: T0,
            task_ids: vec![],
        };
        assert!(w.a.record_version(&version).await.unwrap());
        w.a.put_hook(&DeliveryHook {
            project_id: project,
            hook_id: "hook-a".into(),
            secret_sealed: vec![1, 2, 3],
            secret_fingerprint: "abcd".into(),
            created_at: T0,
            rotated_at: None,
        })
        .await
        .unwrap();
        assert!(w.b.get_version(project, "v1.0.0").await.unwrap().is_none());
        assert!(w.b.latest_versions(project, 10).await.unwrap().is_empty());
        assert!(w.b.recent_signals(project, 10).await.unwrap().is_empty());
        assert!(w.b.hook_by_id("hook-a").await.unwrap().is_none());
        assert!(w.b.hook_for_project(project).await.unwrap().is_none());
        assert!(!w.b.delete_hook(project).await.unwrap());

        // A signal A logged: B neither sees it nor claims or settles it.
        let signal = DeliverySignal {
            id: uuid::Uuid::now_v7(),
            project_id: project,
            kind: SignalKind::Released,
            source: SignalSource::Cli,
            version: Some("v1.0.0".into()),
            sha: None,
            environment: None,
            url: None,
            delivery_id: Some("delivery-1".into()),
            outcome: SignalOutcome::Applied,
            matched: 0,
            received_at: T0,
        };
        assert_eq!(
            w.a.insert_signal(&signal).await.unwrap(),
            SignalInsert::Inserted
        );
        let recent = w.a.recent_signals(project, 10).await.unwrap();
        assert!(w.b.recent_signals(project, 10).await.unwrap().is_empty());
        assert!(!w.b.signal_seen(project, "delivery-1").await.unwrap());
        let lease = uuid::Uuid::now_v7();
        let _ =
            w.b.claim_signal(&signal, lease, T0 + Duration::minutes(5), T0)
                .await;
        assert!(
            !w.b.settle_signal(signal.id, lease, SignalOutcome::Refused, 0)
                .await
                .unwrap()
        );
        assert!(w.b.tasks_moved_by(signal.id).await.unwrap().is_empty());
        assert_eq!(w.a.recent_signals(project, 10).await.unwrap(), recent);
        assert!(w.a.signal_seen(project, "delivery-1").await.unwrap());
        assert!(w.a.hook_by_id("hook-a").await.unwrap().is_some());
        assert_eq!(
            w.a.get_version(project, "v1.0.0")
                .await
                .unwrap()
                .unwrap()
                .version,
            "v1.0.0"
        );
    }
);
