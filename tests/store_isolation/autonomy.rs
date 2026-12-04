use super::*;
use axle::store::{AutonomyBlock, AutonomyMarks};

pg_scope_matrix!(
    scope_isolation_autonomy,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let later = T0 + Duration::hours(1);
        assert_eq!(
            w.b.autonomy_marks(w.task.id, w.me.agent.id).await.unwrap(),
            AutonomyMarks::default()
        );
        assert!(
            w.b.autonomy_open_tasks(w.project(), later, 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            !w.a.autonomy_open_tasks(w.project(), later, 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            w.b.session_billing(&[w.me.session.id])
                .await
                .unwrap()
                .is_empty()
        );
        let mut block = w.finish();
        block.to = Some(TaskStatus::Blocked);
        block.clear_owner = false;
        block.lease = LeaseUpdate::Keep;
        block.event = w.event(TaskEventKind::Blocked);
        let blocked =
            w.b.block_for_autonomy(
                &AutonomyBlock {
                    task: w.task.id,
                    owner: w.me.session.id,
                    owner_agent: w.me.agent.id,
                    version: w.task.version,
                    since: T0,
                },
                &block,
            )
            .await
            .unwrap();
        assert!(blocked.is_none());
        w.assert_task_unchanged().await;
    }
);
