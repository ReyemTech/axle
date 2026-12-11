use super::*;
use axle::domain::LinkKind;
use axle::store::{RelateRequest, Related};

pg_scope_matrix!(
    scope_isolation_links,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let other = w
            .tasks
            .create(
                Caller::Agent(&w.me),
                NewTask {
                    project_id: w.project(),
                    title: "related".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        let add = [(other.id, LinkKind::Relates)];
        let related =
            w.a.relate_tasks(&RelateRequest {
                task: w.task.id,
                add: &add,
                remove: &[],
                editor: None,
                token: None,
                max_links: 10,
                until: &[],
                default_until: &[],
                cancel: None,
                event: w.event(TaskEventKind::Edited),
            })
            .await
            .unwrap();
        assert!(matches!(related, Related::Applied { .. }), "{related:?}");
        let links = w.a.task_links(w.task.id).await.unwrap();
        assert_eq!(links.len(), 1);

        assert!(w.b.task_links(w.task.id).await.unwrap().is_empty());
        let from_b =
            w.b.relate_tasks(&RelateRequest {
                task: w.task.id,
                add: &[],
                remove: &[other.id],
                editor: None,
                token: None,
                max_links: 10,
                until: &[],
                default_until: &[],
                cancel: None,
                event: w.event(TaskEventKind::Edited),
            })
            .await;
        assert!(!matches!(from_b, Ok(Related::Applied { .. })), "{from_b:?}");
        assert_eq!(w.a.task_links(w.task.id).await.unwrap(), links);
    }
);

pg_scope_matrix!(
    scope_isolation_dependency_until,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let blocker = w
            .tasks
            .create(
                Caller::Agent(&w.me),
                NewTask {
                    project_id: w.project(),
                    title: "blocker".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        let add = [(blocker.id, LinkKind::BlockedBy)];
        let until = [(blocker.id, axle::domain::DependUntil::Released)];
        let related =
            w.a.relate_tasks(&RelateRequest {
                task: w.task.id,
                add: &add,
                remove: &[],
                editor: None,
                token: None,
                max_links: 10,
                until: &until,
                default_until: &[],
                cancel: None,
                event: w.event(TaskEventKind::Edited),
            })
            .await
            .unwrap();
        assert!(matches!(related, Related::Applied { .. }), "{related:?}");
        let links = w.a.task_links(w.task.id).await.unwrap();
        assert_eq!(links[0].until, Some(axle::domain::DependUntil::Released));
        let gated = w.a.unsatisfied_blockers(w.task.id).await.unwrap();
        assert_eq!(gated.len(), 1);
        assert_eq!(gated[0].id, blocker.id);

        // The other scope sees neither the link nor the gate, and cannot link to the blocker.
        assert!(w.b.task_links(w.task.id).await.unwrap().is_empty());
        assert!(
            w.b.unsatisfied_blockers(w.task.id)
                .await
                .unwrap()
                .is_empty()
        );
        let from_b =
            w.b.relate_tasks(&RelateRequest {
                task: w.task.id,
                add: &add,
                remove: &[],
                editor: None,
                token: None,
                max_links: 10,
                until: &until,
                default_until: &[],
                cancel: None,
                event: w.event(TaskEventKind::Edited),
            })
            .await;
        assert!(!matches!(from_b, Ok(Related::Applied { .. })), "{from_b:?}");
        assert_eq!(w.a.task_links(w.task.id).await.unwrap(), links);
    }
);

pg_scope_matrix!(
    scope_isolation_dependency_notices,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        use axle::domain::{Actor, DeliveryStage};
        use axle::store::{NoticeKey, NoticeKind, NoticeWoke, StageMove};
        let w = World::new(a, b).await;
        let other = w
            .tasks
            .create(
                Caller::Agent(&w.me),
                NewTask {
                    project_id: w.project(),
                    title: "related".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        let add = [(other.id, LinkKind::Relates)];
        w.a.relate_tasks(&RelateRequest {
            task: w.task.id,
            add: &add,
            remove: &[],
            editor: None,
            token: None,
            max_links: 10,
            until: &[],
            default_until: &[],
            cancel: None,
            event: w.event(TaskEventKind::Edited),
        })
        .await
        .unwrap();
        // A's task is merged: its related task gets an FYI notice, in A only.
        let moved =
            w.a.advance_stage(&StageMove {
                task: w.task.id,
                to: DeliveryStage::Merged,
                implied: vec![DeliveryStage::InPr],
                signal_id: None,
                detail: None,
                actor: Actor::Human,
                token: None,
                now: T0,
                unblock: None,
            })
            .await
            .unwrap();
        assert!(moved.is_some());
        let notices = w.a.task_notices(other.id).await.unwrap();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert_eq!(notices[0].kind, NoticeKind::Fyi);
        assert_eq!(w.a.recent_notices(10).await.unwrap(), notices);

        assert!(w.b.task_notices(other.id).await.unwrap().is_empty());
        assert!(w.b.task_notices(w.task.id).await.unwrap().is_empty());
        assert!(w.b.recent_notices(10).await.unwrap().is_empty());
        let key = NoticeKey {
            dependent: other.id,
            blocker: w.task.id,
            stage: "merged",
            kind: NoticeKind::Fyi,
        };
        assert!(
            !w.b.record_notice_wake(&key, NoticeWoke::Sent, "from b")
                .await
                .unwrap()
        );
        assert_eq!(w.a.task_notices(other.id).await.unwrap()[0].woke, None);
    }
);
