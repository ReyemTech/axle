use super::*;
use axle::store::WorkspaceWrite;

pg_scope_matrix!(
    scope_isolation_workspace,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let write = WorkspaceWrite {
            session: w.me.session.id,
            actor: actor(&w.me),
            host: HOST,
            path: "/src/isolated/.worktrees/a",
            branch: Some("feat/a"),
            now: T0,
            token: Some(w.token),
            explicit: Some((w.task.id, w.me.agent.id)),
        };
        w.a.record_workspace(&write).await.unwrap();
        let ws =
            w.a.task_workspace(w.task.id)
                .await
                .unwrap()
                .expect("A's workspace");
        assert!(w.b.task_workspace(w.task.id).await.unwrap().is_none());
        let from_b =
            w.b.record_workspace(&WorkspaceWrite {
                path: "/elsewhere",
                ..write
            })
            .await
            .unwrap();
        assert!(from_b.is_empty());
        assert_eq!(w.a.task_workspace(w.task.id).await.unwrap(), Some(ws));
    }
);
