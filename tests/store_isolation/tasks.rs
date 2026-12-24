use super::*;
use axle::store::{ClaimRequest, Claimant, EditRequest, TaskFilter};

pg_scope_matrix!(
    scope_isolation_tasks,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let id = w.task.id;
        assert!(w.b.get_task(id).await.unwrap().is_none());
        assert!(
            w.b.list_tasks(&TaskFilter::default())
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(w.b.count_tasks(&TaskFilter::default()).await.unwrap(), 0);
        let search = axle::store::OptionSearch {
            limit: 50,
            ..Default::default()
        };
        assert!(w.b.task_options(&search).await.unwrap().is_empty());
        assert_eq!(w.a.task_options(&search).await.unwrap().len(), 1);
        assert!(w.b.task_events(id).await.unwrap().is_empty());
        assert!(w.b.task_projects(id).await.unwrap().is_empty());
        let short = id.to_string()[..8].to_string();
        assert!(
            w.b.task_by_short_id(w.project(), &short)
                .await
                .unwrap()
                .is_none()
        );
        assert!(!w.b.session_held_task(id, w.me.session.id).await.unwrap());

        // Guarded writes on A's task apply nothing.
        let mine = w.b_session().await;
        let claim = ClaimRequest {
            claimant: Claimant {
                agent: mine.agent.id,
                session: mine.session.id,
                token: mine.session.token_id,
                project: Some(project_of(&mine)),
                harness: HARNESS.into(),
                host: HOST.into(),
            },
            now: T0,
            live_since: T0 - Duration::hours(1),
            default_ttl: Duration::hours(1),
            event_id: uuid::Uuid::now_v7(),
        };
        let _ = w.b.claim_task(id, &claim).await;
        assert!(
            w.b.claim_next_task(w.project(), &claim)
                .await
                .unwrap()
                .is_none()
        );
        assert!(w.b.transition_task(&w.finish()).await.unwrap().is_none());
        let edited =
            w.b.edit_task(&EditRequest {
                task: id,
                title: Some("taken over"),
                body: None,
                docs: None,
                expected_prs: None,
                clear_eligibility: false,
                agent: w.me.agent.id,
                session: w.me.session.id,
                token: Some(w.token),
                event: w.event(TaskEventKind::Edited),
            })
            .await
            .unwrap();
        assert!(edited.is_none());
        let _ =
            w.b.append_task_event(&w.event(TaskEventKind::Renewed))
                .await;
        assert_eq!(
            w.b.extend_session_leases(w.me.session.id, T0, Duration::hours(1))
                .await
                .unwrap(),
            0
        );

        w.assert_task_unchanged().await;
        assert_eq!(
            w.a.task_events(id).await.unwrap().len(),
            2,
            "created, claimed"
        );
        assert!(
            w.b.list_tasks(&TaskFilter::default())
                .await
                .unwrap()
                .is_empty()
        );
    }
);
