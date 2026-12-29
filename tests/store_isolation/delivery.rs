use super::*;
use axle::domain::{DeliveryStage, PrLinkedBy};
use axle::store::{CompleteRequest, LinkOutcome, LinkPrRequest, NewTaskPr, StageMove};

pub const PR_URL: &str = "https://github.com/acme/isolated/pull/7";

/// Links A's task to PR 7 in A.
pub async fn link(w: &World) {
    let linked =
        w.a.link_pr(&LinkPrRequest {
            task: w.task.id,
            pr: NewTaskPr {
                repo: "acme/isolated".into(),
                number: Some(7),
                url: PR_URL.into(),
                linked_by: PrLinkedBy::Agent,
                project_id: None,
            },
            actor: actor(&w.me),
            token: Some(w.token),
            now: T0,
        })
        .await
        .unwrap();
    assert!(matches!(linked, LinkOutcome::Linked { .. }), "{linked:?}");
}

pg_scope_matrix!(
    scope_isolation_delivery,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        link(&w).await;
        let task = w.task_in_a().await;
        let pr = w.a.task_pr(w.task.id).await.unwrap().expect("A's PR");
        assert!(w.b.task_pr(w.task.id).await.unwrap().is_none());
        assert!(w.b.task_prs(&[w.task.id]).await.unwrap().is_empty());
        assert!(w.b.task_stages(w.task.id).await.unwrap().is_empty());
        assert!(w.b.delivery_in_flight().await.unwrap().is_empty());
        assert!(w.b.delivery_settled(T0).await.unwrap().is_empty());
        assert!(w.b.list_project_delivery().await.unwrap().is_empty());
        assert!(
            w.b.get_project_delivery(w.project())
                .await
                .unwrap()
                .is_none()
        );

        // Moving A's task from B applies nothing.
        let moved =
            w.b.advance_stage(&StageMove {
                task: w.task.id,
                to: DeliveryStage::Merged,
                implied: vec![],
                signal_id: None,
                detail: None,
                actor: actor(&w.me),
                token: Some(w.token),
                now: T0,
                unblock: None,
            })
            .await
            .unwrap();
        assert!(moved.is_none());
        assert!(
            w.b.mark_delivered(w.task.id, actor(&w.me), Some(w.token), T0, None)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            w.b.complete_task(&CompleteRequest {
                transition: w.finish(),
                link: None,
                push_head: None,
                child_specs: None,
                released_only: false,
            })
            .await
            .unwrap()
            .is_none()
        );
        assert!(
            w.b.unlink_pr(w.task.id, PR_URL, actor(&w.me), Some(w.token), T0)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(w.task_in_a().await, task);
        assert_eq!(w.a.task_pr(w.task.id).await.unwrap(), Some(pr));
    }
);
