//! Composite scope foreign keys: a row in scope B that names A's id is refused by the
//! database (23503), not only hidden. Foreign-key checks ignore row-level security, so this
//! is the only thing that stops an unguarded insert from pointing across scopes.
use super::*;
use axle::domain::{LinkKind, MergeMethod, Message, MessageKind, WaitingOn};
use axle::store::{BlockWrite, PendingPrMerge, RelateRequest, Related, StoreError};
use sqlx::AssertSqlSafe;

/// Whether `err` is a foreign-key violation.
fn fk_refused(err: &StoreError) -> bool {
    match err {
        StoreError::Database(e) => e
            .as_database_error()
            .and_then(|d| d.code())
            .is_some_and(|c| c == "23503"),
        _ => false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cross_scope_reference_refused() {
    let (a, b, schema) = common::pg_two_scopes().await;
    let raw = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect_with(schema.options_as(common::APP_ROLE))
        .await
        .expect("connect as the app role");
    let outcome = common::catch_body({
        let raw = raw.clone();
        async move {
            let w = World::new(a, b).await;
            super::delivery::link(&w).await;
            let a_task = w.task.id;
            let pr_in_a = w.a.task_pr(a_task).await.unwrap();

            // B's own project, session and claimed task.
            let mine = w.b_session().await;
            let b_tasks = TaskService::new(
                w.b.clone(),
                w.clock.clone(),
                Duration::minutes(15),
                Duration::hours(2),
                Duration::seconds(90),
            );
            let b_task = b_tasks
                .create(
                    Caller::Agent(&mine),
                    NewTask {
                        project_id: project_of(&mine),
                        title: "b's work".into(),
                        ..NewTask::default()
                    },
                )
                .await
                .unwrap();
            let b_task = match b_tasks.claim(&mine, b_task.id).await.unwrap() {
                ClaimOutcome::Claimed(t) => t,
                other => panic!("claim: {other:?}"),
            };

            // A pending merge on A's task: refused, and A's own still starts afterwards.
            let pending = PendingPrMerge {
                pr_url: super::delivery::PR_URL.into(),
                uuid: "merge-b".into(),
                head_sha: "abc".into(),
                method: MergeMethod::Squash,
            };
            let err = w.b.start_pr_merge(a_task, &pending).await.unwrap_err();
            assert!(fk_refused(&err), "start_pr_merge: {err}");
            assert!(
                w.a.start_pr_merge(
                    a_task,
                    &PendingPrMerge {
                        uuid: "merge-a".into(),
                        ..pending.clone()
                    }
                )
                .await
                .unwrap()
            );
            let held =
                w.a.pending_pr_merge(a_task)
                    .await
                    .unwrap()
                    .expect("A's merge");
            assert_eq!(held.uuid, "merge-a");

            // A message about A's task.
            let note = Message {
                id: MessageId::new(),
                project_id: Some(project_of(&mine)),
                from: actor(&mine),
                to: Address::Task(a_task),
                subject: None,
                body: "about your task".into(),
                importance: Importance::Normal,
                task_id: Some(a_task),
                reply_to: None,
                created_at: T0,
                kind: MessageKind::Message,
                options: Vec::new(),
            };
            let err =
                w.b.insert_message(&note, Some(mine.session.token_id))
                    .await
                    .unwrap_err();
            assert!(fk_refused(&err), "insert_message: {err}");

            // A task whose request chain starts at A's task, or whose home is A's project.
            let event_for = |task: &Task| TaskEvent {
                id: uuid::Uuid::now_v7(),
                task_id: task.id,
                at: T0,
                actor: actor(&mine),
                kind: TaskEventKind::Created,
                note: None,
                payload: None,
            };
            let first_for = |task: &Task| Message {
                id: MessageId::new(),
                project_id: Some(task.project_id),
                from: actor(&mine),
                to: Address::Task(task.id),
                subject: Some(task.title.clone()),
                body: String::new(),
                importance: Importance::Normal,
                task_id: Some(task.id),
                reply_to: None,
                created_at: T0,
                kind: MessageKind::Message,
                options: Vec::new(),
            };
            let fresh = || Task {
                id: axle::domain::TaskId::new(),
                status: TaskStatus::Open,
                owner_session_id: None,
                owner_agent_id: None,
                lease_expires_at: None,
                lease_epoch: 0,
                version: 0,
                ..b_task.clone()
            };
            for (what, task) in [
                (
                    "origin_task_id",
                    Task {
                        origin_task_id: Some(a_task),
                        request_depth: 1,
                        ..fresh()
                    },
                ),
                (
                    "project_id",
                    Task {
                        project_id: w.project(),
                        ..fresh()
                    },
                ),
            ] {
                let err =
                    w.b.insert_task(
                        &task,
                        &[],
                        None,
                        None,
                        &event_for(&task),
                        &first_for(&task),
                        &[],
                    )
                    .await
                    .unwrap_err();
                assert!(fk_refused(&err), "insert_task {what}: {err}");
                assert!(w.b.get_task(task.id).await.unwrap().is_none(), "{what}");
            }
            // A subtask of A's task: the placement check, which reads under row-level
            // security, answers first and writes nothing.
            let child = Task {
                parent_id: Some(a_task),
                ..fresh()
            };
            let placed =
                w.b.insert_task(
                    &child,
                    &[],
                    None,
                    None,
                    &event_for(&child),
                    &first_for(&child),
                    &[],
                )
                .await
                .unwrap();
            assert!(
                matches!(placed, axle::store::TaskInsert::ProjectMismatch),
                "{placed:?}"
            );

            // Waiting on A's task: the store's check (under row-level security) refuses it,
            // and the raw write it guards is refused by the foreign key.
            let mut wait = w.finish();
            wait.task = b_task.id;
            wait.to = Some(TaskStatus::Blocked);
            wait.lease = LeaseUpdate::Clear;
            wait.clear_owner = false;
            wait.token = Some(mine.session.token_id);
            wait.event = TaskEvent {
                id: uuid::Uuid::now_v7(),
                task_id: b_task.id,
                at: T0,
                actor: actor(&mine),
                kind: TaskEventKind::Blocked,
                note: None,
                payload: None,
            };
            wait.block = Some(BlockWrite {
                ask: None,
                options: None,
                question_revision: None,
                question_since: None,
                reason: Some("waiting".into()),
                waiting_on: Some(WaitingOn::Task(a_task)),
                unblock: None,
                record_previous: false,
                until: None,
            });
            wait.unblock = None;
            assert!(w.b.transition_task(&wait).await.unwrap().is_none());
            let b_scope: String =
                sqlx::query_scalar("SELECT id::text FROM scopes WHERE name = 'b'")
                    .fetch_one(&raw)
                    .await
                    .unwrap();
            let mut tx = raw.begin().await.unwrap();
            sqlx::query(AssertSqlSafe(format!(
                "SELECT set_config('axl.scope_id', '{b_scope}', true)"
            )))
            .execute(&mut *tx)
            .await
            .unwrap();
            let err = sqlx::query(
                "UPDATE tasks SET status = 'blocked', waiting_kind = 'task',
                                  waiting_task_id = $1
                  WHERE id = $2",
            )
            .bind(a_task.as_uuid())
            .bind(b_task.id.as_uuid())
            .execute(&mut *tx)
            .await
            .unwrap_err();
            let db = err.as_database_error().expect("a database error");
            assert_eq!(db.code().as_deref(), Some("23503"), "{err}");
            assert_eq!(db.constraint(), Some("tasks_waiting_task_id_fkey"));
            tx.rollback().await.unwrap();
            let b_now = w.b.get_task(b_task.id).await.unwrap().unwrap();
            assert_eq!(b_now.status, TaskStatus::Claimed);

            // A link to A's task: the store's pre-check answers, unchanged.
            let add = [(a_task, LinkKind::Relates)];
            let related =
                w.b.relate_tasks(&RelateRequest {
                    task: b_task.id,
                    add: &add,
                    remove: &[],
                    editor: None,
                    token: None,
                    max_links: 10,
                    until: &[],
                    default_until: &[],
                    cancel: None,
                    event: TaskEvent {
                        id: uuid::Uuid::now_v7(),
                        task_id: b_task.id,
                        at: T0,
                        actor: actor(&mine),
                        kind: TaskEventKind::Edited,
                        note: None,
                        payload: None,
                    },
                })
                .await
                .unwrap();
            assert!(
                matches!(related, Related::UnknownTarget(t) if t == a_task),
                "{related:?}"
            );

            // A is unchanged throughout.
            w.assert_task_unchanged().await;
            assert_eq!(w.a.task_pr(a_task).await.unwrap(), pr_in_a);
            assert!(
                w.a.task_thread(a_task)
                    .await
                    .unwrap()
                    .iter()
                    .all(|m| m.id != note.id)
            );
            assert!(w.a.task_links(a_task).await.unwrap().is_empty());
        }
    })
    .await;
    raw.close().await;
    schema.drop().await;
    common::resume(outcome);
}
