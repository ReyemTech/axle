use crate::common;

use std::path::Path;
use std::sync::Arc;

use axle::clock::TestClock;
use axle::delivery::stages::CompletionTarget;
use axle::domain::{
    Actor, Address, DeliveryStage, DeploySource, Eligibility, Importance, Message, MessageId,
    MessageKind, PlanState, ProjectDelivery, ReleaseSource, Task, TaskEvent, TaskEventKind, TaskId,
    TaskStatus, WaitingOn, short_id,
};
use axle::domain::{
    DeliverySignal, PrLinkedBy, Project, SessionId, SignalKind, SignalOutcome, SignalSource,
};
use axle::service::delivery::{DeliveryError, DeliveryService};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, Completion, NewTask, TaskError, TaskService};
use axle::store::{
    CompleteRequest, DoneFilter, ExternalRef, LeaseUpdate, LinkOutcome, LinkPrRequest,
    LinkedTransition, NewTaskPr, SignalInsert, StageMove, StageMoved, Store, StoreError,
    TaskFilter, TaskInsert, TaskSourceEffectClaim, TransitionRequest,
};
use time::macros::datetime;
use uuid::Uuid;

const T0: time::OffsetDateTime = datetime!(2026-11-28 9:00 UTC);

#[test]
fn short_id_is_uuid_tail() {
    let id: TaskId = "0193b2c4-7a10-7c3e-8b1d-9f1a4deae8e3".parse().unwrap();
    assert_eq!(short_id(id), "axl-4deae8e3");
    let upper: TaskId = "0193B2C4-7A10-7C3E-8B1D-9F1A4DEAE8E3".parse().unwrap();
    assert_eq!(short_id(upper), "axl-4deae8e3");
}

#[test]
fn delivery_stages_are_ordered() {
    let ranks: Vec<u8> = DeliveryStage::ALL.iter().map(|s| s.rank()).collect();
    assert_eq!(ranks, [1, 2, 3, 4]);
    assert!(DeliveryStage::InPr < DeliveryStage::Deployed);
    assert_eq!(DeliveryStage::InPr.label(), "In PR");
    for s in DeliveryStage::ALL {
        assert_eq!(s.as_str().parse::<DeliveryStage>().unwrap(), s);
    }
}

store_matrix!(delivering_round_trips, |store: Arc<dyn Store>| async move {
    let project = store
        .upsert_project("github.com/reyemtech/axle", "axle", T0)
        .await
        .unwrap();
    let task = Task {
        id: TaskId::new(),
        project_id: project.id,
        parent_id: None,
        title: "ship it".into(),
        body: String::new(),
        status: TaskStatus::Delivering,
        owner_session_id: None,
        owner_agent_id: None,
        lease_expires_at: None,
        lease_epoch: 0,
        lease_ttl: None,
        eligibility: Eligibility::default(),
        created_by: Actor::from_ids(None, None),
        created_at: T0,
        updated_at: T0,
        done_at: None,
        acked_at: None,
        version: 0,
        expected_prs: None,
        requires_plan: false,
        plan_state: PlanState::None,
        block: None,
        sanctioned: false,
        request_depth: 0,
        origin_task_id: None,
        request_chain: Vec::new(),
        request_dedupe_key: None,
        rank: None,
        plan_only: false,
        docs: Vec::new(),
        priority: axle::domain::Priority::Normal,
        size: axle::store::TaskSize::default(),
        requirements: axle::store::TaskRequirements::default(),
        delivery_stage: Some(DeliveryStage::Merged),
    };
    let event = TaskEvent {
        id: Uuid::now_v7(),
        task_id: task.id,
        at: T0,
        actor: Actor::from_ids(None, None),
        kind: TaskEventKind::Created,
        note: None,
        payload: None,
    };
    let first = Message {
        id: MessageId::new(),
        project_id: Some(task.project_id),
        from: task.created_by,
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
    assert_eq!(
        store
            .insert_task(&task, &[], None, None, &event, &first, &[])
            .await
            .unwrap(),
        TaskInsert::Inserted { sanctioned: false }
    );
    let read = store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(read, task);
    assert_eq!(read.status, TaskStatus::Delivering);
    assert_eq!(read.delivery_stage, Some(DeliveryStage::Merged));
});

/// Copies the migrations of `backend` numbered before 0012 (the delivery migration) into a
/// fresh directory, so a database can be built at the state before it.
fn migrations_before_delivery(backend: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("axle-mig-{}", Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("migrations")
        .join(backend);
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        let number: u32 = name[..4].parse().unwrap();
        if number < 12 {
            std::fs::copy(entry.path(), dir.join(&name)).unwrap();
        }
    }
    dir
}

/// The delivery migration rebuilds `tasks` on SQLite: a done task keeps `done_at` and
/// `acked_at`, a blocked task keeps its 0006 block detail, a 0007 link survives, a work
/// request keeps its 0010 columns, and every earlier index survives next to the new one.
#[tokio::test]
async fn migration_keeps_earlier_columns_sqlite() {
    use axle::store::sqlite::SqliteStore;
    use sqlx::Row;
    use sqlx::sqlite::SqlitePoolOptions;

    let path = std::env::temp_dir().join(format!("axle-test-{}.db", Uuid::now_v7()));
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!("sqlite://{}?mode=rwc", path.display()))
        .await
        .unwrap();
    let dir = migrations_before_delivery("sqlite");
    sqlx::migrate::Migrator::new(dir.as_path())
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();

    let project = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO projects (id, key, display_name, created_at)
         VALUES (?, 'p', 'p', '2026-11-01T00:00:00.000000Z')",
    )
    .bind(&project)
    .execute(&pool)
    .await
    .unwrap();
    let done_id = TaskId::new();
    sqlx::query(
        "INSERT INTO tasks (id, project_id, title, status, created_at, updated_at, done_at,
                            acked_at, requires_plan, plan_state)
         VALUES (?, ?, 't', 'done', '2026-11-20T00:00:00.000000Z', '2026-11-26T09:00:00.000000Z',
                 '2026-11-26T09:00:00.000000Z', '2026-11-27T09:00:00.000000Z', 1, 'approved')",
    )
    .bind(done_id.to_string())
    .bind(&project)
    .execute(&pool)
    .await
    .unwrap();
    // History referencing the task must survive the table rebuild.
    let event_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO task_events (id, task_id, kind, note, created_at)
         VALUES (?, ?, 'done', 'shipped', '2026-11-26T09:00:00.000000Z')",
    )
    .bind(&event_id)
    .bind(done_id.to_string())
    .execute(&pool)
    .await
    .unwrap();

    // A blocked task waiting on the done one (0006) and linked to it (0007).
    let blocked_id = TaskId::new();
    sqlx::query(
        "INSERT INTO tasks (id, project_id, title, status, created_at, updated_at, block_reason,
                            blocked_at, waiting_kind, waiting_task_id, waiting_text, unblock_text)
         VALUES (?, ?, 'b', 'blocked', '2026-11-20T00:00:00.000000Z',
                 '2026-11-26T10:00:00.000000Z', 'needs the API', '2026-11-26T10:00:00.000000Z',
                 'task', ?, NULL, 'the API task ships')",
    )
    .bind(blocked_id.to_string())
    .bind(&project)
    .bind(done_id.to_string())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO task_links (task_id, target_id, kind, created_at)
         VALUES (?, ?, 'follow-up', '2026-11-26T10:00:00.000000Z')",
    )
    .bind(blocked_id.to_string())
    .bind(done_id.to_string())
    .execute(&pool)
    .await
    .unwrap();

    // A work request (0010): its status and request columns must survive the rebuild.
    let request_id = TaskId::new();
    sqlx::query(
        "INSERT INTO tasks (id, project_id, title, status, created_at, updated_at, sanctioned,
                            request_depth, origin_task_id, request_chain, request_dedupe_key)
         VALUES (?, ?, 'r', 'requested', '2026-11-20T00:00:00.000000Z',
                 '2026-11-26T11:00:00.000000Z', 1, 2, ?, ?, 'dedupe')",
    )
    .bind(request_id.to_string())
    .bind(&project)
    .bind(done_id.to_string())
    .bind(format!("[\"{project}\"]"))
    .execute(&pool)
    .await
    .unwrap();

    let mut before: Vec<String> = sqlx::query("SELECT name FROM pragma_index_list('tasks')")
        .fetch_all(&pool)
        .await
        .unwrap()
        .iter()
        .map(|r| r.get::<String, _>("name"))
        .collect();

    // Opening the store runs 0012.
    let store = SqliteStore::from_pool(pool.clone()).await.unwrap();
    let events = store.task_events(done_id).await.unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].id.to_string(), event_id);
    assert_eq!(events[0].note.as_deref(), Some("shipped"));
    let dangling = sqlx::query("PRAGMA foreign_key_check")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(
        dangling.is_empty(),
        "{} foreign key violations",
        dangling.len()
    );
    let done_index: String = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'tasks_done'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(done_index.contains("WHERE status = 'done'"), "{done_index}");
    let task = store.get_task(done_id).await.unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::Done);
    assert_eq!(task.done_at, Some(datetime!(2026-11-26 9:00 UTC)));
    assert_eq!(task.acked_at, Some(datetime!(2026-11-27 9:00 UTC)));
    assert!(task.requires_plan);
    assert_eq!(task.plan_state, PlanState::Approved);
    assert_eq!(task.delivery_stage, None);
    let blocked = store.get_task(blocked_id).await.unwrap().unwrap();
    assert_eq!(blocked.status, TaskStatus::Blocked);
    let block = blocked.block.expect("block detail survives the rebuild");
    assert_eq!(block.reason, "needs the API");
    assert_eq!(block.since, Some(datetime!(2026-11-26 10:00 UTC)));
    assert_eq!(block.waiting_on, Some(WaitingOn::Task(done_id)));
    assert_eq!(block.unblock.as_deref(), Some("the API task ships"));
    let request = store.get_task(request_id).await.unwrap().unwrap();
    assert_eq!(request.status, TaskStatus::Requested);
    assert!(request.sanctioned);
    assert_eq!(request.request_depth, 2);
    assert_eq!(request.origin_task_id, Some(done_id));
    assert_eq!(request.request_chain.len(), 1);
    assert_eq!(request.request_dedupe_key.as_deref(), Some("dedupe"));
    let links: Vec<(String, String, String)> =
        sqlx::query_as("SELECT task_id, target_id, kind FROM task_links")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        links,
        vec![(
            blocked_id.to_string(),
            done_id.to_string(),
            "follow-up".to_string()
        )]
    );
    // The CHECK on `waiting_kind` came through the rebuild.
    assert!(
        sqlx::query("UPDATE tasks SET waiting_kind = 'bogus' WHERE id = ?")
            .bind(blocked_id.to_string())
            .execute(&pool)
            .await
            .is_err()
    );
    let waiting_index: String = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'tasks_waiting_task'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        waiting_index.contains("WHERE waiting_task_id IS NOT NULL"),
        "{waiting_index}"
    );

    let mut indexes: Vec<String> = sqlx::query("SELECT name FROM pragma_index_list('tasks')")
        .fetch_all(&pool)
        .await
        .unwrap()
        .iter()
        .map(|r| r.get::<String, _>("name"))
        .collect();
    indexes.sort();
    before.push("tasks_delivery".to_string());
    // A later migration (202612102205_tasks_scope_status) adds this one.
    before.push("tasks_scope_status".to_string());
    // Task-source references add this composite key for scoped task foreign keys.
    before.push("tasks_scope_id_id".to_string());
    // Project activity reads use indexed maxima for task creation and update times.
    before.push("project_activity_tasks_created".to_string());
    before.push("project_activity_tasks_updated".to_string());
    // Standing jobs index the tasks that name a job.
    before.push("tasks_standing_job".to_string());
    // The task-mail watermark's pending scan reads live tasks by owner and by creator.
    before.push("tasks_live_creator_agent".to_string());
    before.push("tasks_live_owner_agent".to_string());
    before.sort();
    assert_eq!(indexes, before, "the rebuild keeps every index on tasks");
    // Every index on `tasks` after 0011 (plus the primary key's), and the new one.
    assert_eq!(
        indexes,
        [
            "project_activity_tasks_created",
            "project_activity_tasks_updated",
            "sqlite_autoindex_tasks_1",
            "tasks_delivery",
            "tasks_done",
            "tasks_live_creator_agent",
            "tasks_live_owner_agent",
            "tasks_owner_session",
            "tasks_parent",
            "tasks_project_status",
            "tasks_request_dedupe",
            "tasks_scope_id_id",
            "tasks_scope_status",
            "tasks_standing_job",
            "tasks_waiting_task",
        ]
    );
    // A delivering task is now allowed; an unknown stage is not.
    sqlx::query("UPDATE tasks SET status = 'delivering', delivery_stage = 'merged' WHERE id = ?")
        .bind(done_id.to_string())
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        sqlx::query("UPDATE tasks SET delivery_stage = 'bogus' WHERE id = ?")
            .bind(done_id.to_string())
            .execute(&pool)
            .await
            .is_err()
    );

    drop(store);
    pool.close().await;
    let _ = std::fs::remove_dir_all(dir);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

#[cfg(feature = "pg-tests")]
#[tokio::test]
async fn migration_keeps_earlier_columns_postgres() {
    use axle::store::postgres::PostgresStore;

    let schema = common::pg_bare_schema().await;
    let pool = schema.pool().await;
    let dir = migrations_before_delivery("postgres");
    let outcome = common::catch_body({
        let pool = pool.clone();
        let dir = dir.clone();
        async move {
            sqlx::migrate::Migrator::new(dir.as_path())
                .await
                .unwrap()
                .run(&pool)
                .await
                .unwrap();
            let project = Uuid::now_v7();
            sqlx::query(
                "INSERT INTO projects (id, key, display_name, created_at)
                 VALUES ($1, 'p', 'p', '2026-11-01T00:00:00Z')",
            )
            .bind(project)
            .execute(&pool)
            .await
            .unwrap();
            let done_id = TaskId::new();
            sqlx::query(
                "INSERT INTO tasks (id, project_id, title, status, created_at, updated_at,
                                    done_at, acked_at)
                 VALUES ($1, $2, 't', 'done', '2026-11-20T00:00:00Z', '2026-11-26T09:00:00Z',
                         '2026-11-26T09:00:00Z', '2026-11-27T09:00:00Z')",
            )
            .bind(done_id.as_uuid())
            .bind(project)
            .execute(&pool)
            .await
            .unwrap();

            let store = PostgresStore::from_pool(pool.clone()).await.unwrap();
            let task = store.get_task(done_id).await.unwrap().unwrap();
            assert_eq!(task.status, TaskStatus::Done);
            assert_eq!(task.done_at, Some(datetime!(2026-11-26 9:00 UTC)));
            assert_eq!(task.acked_at, Some(datetime!(2026-11-27 9:00 UTC)));
            assert_eq!(task.delivery_stage, None);

            sqlx::query(
                "UPDATE tasks SET status = 'delivering', delivery_stage = 'merged'
                  WHERE id = $1",
            )
            .bind(done_id.as_uuid())
            .execute(&pool)
            .await
            .unwrap();
            assert!(
                sqlx::query("UPDATE tasks SET delivery_stage = 'bogus' WHERE id = $1")
                    .bind(done_id.as_uuid())
                    .execute(&pool)
                    .await
                    .is_err()
            );
            let indexed: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_indexes
                  WHERE schemaname = current_schema() AND tablename = 'tasks'
                    AND indexname IN ('tasks_project_status', 'tasks_parent',
                                      'tasks_owner_session', 'tasks_done', 'tasks_delivery')",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(indexed, 5);
        }
    })
    .await;
    pool.close().await;
    let _ = std::fs::remove_dir_all(dir);
    schema.drop().await;
    common::resume(outcome);
}

const T1: time::OffsetDateTime = datetime!(2026-11-28 10:00 UTC);
const T2: time::OffsetDateTime = datetime!(2026-11-28 11:00 UTC);

/// Inserts a `delivering` task at `stage` and, when `pr` is set, its `task_prs` row as PR
/// `#pr` (raw SQL: nothing writes `task_prs` through the store yet).
async fn delivering_task(
    store: &dyn Store,
    raw: &common::RawDb,
    project: axle::domain::ProjectId,
    stage: DeliveryStage,
    pr: Option<i64>,
) -> TaskId {
    let task = Task {
        id: TaskId::new(),
        project_id: project,
        parent_id: None,
        title: format!("at {}", stage.as_str()),
        body: String::new(),
        status: TaskStatus::Delivering,
        owner_session_id: None,
        owner_agent_id: None,
        lease_expires_at: None,
        lease_epoch: 0,
        lease_ttl: None,
        eligibility: Eligibility::default(),
        created_by: Actor::from_ids(None, None),
        created_at: T0,
        updated_at: T0,
        done_at: None,
        acked_at: None,
        version: 0,
        expected_prs: None,
        requires_plan: false,
        plan_state: PlanState::None,
        block: None,
        sanctioned: false,
        request_depth: 0,
        origin_task_id: None,
        request_chain: Vec::new(),
        request_dedupe_key: None,
        rank: None,
        plan_only: false,
        docs: Vec::new(),
        priority: axle::domain::Priority::Normal,
        size: axle::store::TaskSize::default(),
        requirements: axle::store::TaskRequirements::default(),
        delivery_stage: Some(stage),
    };
    let event = TaskEvent {
        id: Uuid::now_v7(),
        task_id: task.id,
        at: T0,
        actor: Actor::from_ids(None, None),
        kind: TaskEventKind::Created,
        note: None,
        payload: None,
    };
    let first = Message {
        id: MessageId::new(),
        project_id: Some(project),
        from: task.created_by,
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
    assert_eq!(
        store
            .insert_task(&task, &[], None, None, &event, &first, &[])
            .await
            .unwrap(),
        TaskInsert::Inserted { sanctioned: false }
    );
    if let Some(n) = pr {
        raw.execute(&format!(
            "INSERT INTO task_prs (task_id, project_id, repo, number, url, linked_by, linked_at)
             VALUES ('{}', '{project}', 'reyemtech/axle', {n},
                     'https://github.com/reyemtech/axle/pull/{n}', 'agent',
                     '2026-11-20T00:00:00.000000Z')",
            task.id
        ))
        .await;
    }
    // The task's own stage lives in `task_stages`.
    reach_stage(raw, task.id, stage).await;
    task.id
}

/// Saves `project`'s default settings with `stages`, returning the tasks the recompute moved.
async fn settings(
    store: &dyn Store,
    project: &axle::domain::Project,
    stages: &[DeliveryStage],
    at: time::OffsetDateTime,
) -> Vec<Task> {
    let mut d = ProjectDelivery::defaults(project, at);
    d.stages = stages.to_vec();
    store
        .set_project_delivery(&d, None, None)
        .await
        .unwrap()
        .moved
}

fn delivered_notes(events: &[TaskEvent]) -> Vec<Option<String>> {
    events
        .iter()
        .filter(|e| e.kind == TaskEventKind::Delivered)
        .map(|e| e.note.clone())
        .collect()
}

store_matrix!(
    delivery_settings_default_absent,
    |store: Arc<dyn Store>| async move {
        let project = store
            .upsert_project("github.com/reyemtech/axle", "axle", T0)
            .await
            .unwrap();
        assert_eq!(store.get_project_delivery(project.id).await.unwrap(), None);
        assert!(store.list_project_delivery().await.unwrap().is_empty());
    }
);

store_matrix!(
    delivery_settings_round_trip,
    |store: Arc<dyn Store>| async move {
        let project = store
            .upsert_project("github.com/reyemtech/axle", "axle", T0)
            .await
            .unwrap();
        let other = store
            .upsert_project("gitlab.com/acme/tool", "tool", T0)
            .await
            .unwrap();
        let mut d = ProjectDelivery::defaults(&project, T1);
        d.stages = vec![DeliveryStage::InPr, DeliveryStage::Released];
        d.release_source = ReleaseSource::GithubTags;
        d.tag_pattern = Some("web-v*".into());
        d.deploy_source = DeploySource::None;
        d.required_environment = "prod-eu".into();
        assert!(
            store
                .set_project_delivery(&d, None, None)
                .await
                .unwrap()
                .moved
                .is_empty()
        );
        assert_eq!(
            store.get_project_delivery(project.id).await.unwrap(),
            Some(d.clone())
        );

        // The upsert replaces every field.
        let mut changed = d.clone();
        changed.stages = Vec::new();
        changed.repo = None;
        changed.github_enabled = false;
        changed.release_source = ReleaseSource::Generic;
        changed.tag_pattern = None;
        changed.deploy_source = DeploySource::Generic;
        changed.required_environment = "staging".into();
        changed.updated_at = T2;
        store
            .set_project_delivery(&changed, None, None)
            .await
            .unwrap();
        assert_eq!(
            store.get_project_delivery(project.id).await.unwrap(),
            Some(changed.clone())
        );

        let o = ProjectDelivery::defaults(&other, T1);
        store.set_project_delivery(&o, None, None).await.unwrap();
        let mut all = store.list_project_delivery().await.unwrap();
        all.sort_by_key(|d| d.project_id.to_string());
        let mut want = vec![changed, o];
        want.sort_by_key(|d| d.project_id.to_string());
        assert_eq!(all, want);
    }
);

store_matrix_raw!(
    stages_off_recomputes_delivering,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        use DeliveryStage::*;
        let project = store
            .upsert_project("github.com/reyemtech/axle", "axle", T0)
            .await
            .unwrap();
        assert!(
            settings(&*store, &project, &[InPr, Merged, Released], T0)
                .await
                .is_empty()
        );
        let at_pr = delivering_task(&*store, &raw, project.id, InPr, Some(12)).await;
        let at_merged = delivering_task(&*store, &raw, project.id, Merged, Some(13)).await;

        let moved = settings(&*store, &project, &[InPr, Merged], T1).await;
        assert_eq!(moved.iter().map(|t| t.id).collect::<Vec<_>>(), [at_merged]);
        let merged = store.get_task(at_merged).await.unwrap().unwrap();
        assert_eq!(moved[0], merged);
        assert_eq!(merged.status, TaskStatus::Done);
        assert_eq!(merged.done_at, Some(T1));
        assert_eq!(merged.updated_at, T1);
        assert_eq!(merged.version, 1);
        assert_eq!(merged.delivery_stage, Some(Merged));
        let events = store.task_events(at_merged).await.unwrap();
        assert_eq!(
            delivered_notes(&events),
            [Some("Merged is now the last delivery stage".to_string())]
        );
        let delivered = events.last().unwrap();
        assert_eq!(delivered.at, T1);
        assert_eq!(delivered.actor, Actor::from_ids(None, None));

        let pr = store.get_task(at_pr).await.unwrap().unwrap();
        assert_eq!(pr.status, TaskStatus::Delivering);
        assert_eq!(pr.done_at, None);
        assert!(delivered_notes(&store.task_events(at_pr).await.unwrap()).is_empty());

        let moved = settings(&*store, &project, &[], T2).await;
        assert_eq!(moved.iter().map(|t| t.id).collect::<Vec<_>>(), [at_pr]);
        let pr = store.get_task(at_pr).await.unwrap().unwrap();
        assert_eq!(pr.status, TaskStatus::Done);
        assert_eq!(pr.done_at, Some(T2));
        assert_eq!(
            delivered_notes(&store.task_events(at_pr).await.unwrap()),
            [Some("delivery stages turned off".to_string())]
        );
        // The task already done is untouched.
        assert_eq!(store.get_task(at_merged).await.unwrap().unwrap(), merged);
    }
);

store_matrix_raw!(
    reapplying_delivery_settings_finishes_already_final_tasks,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        use DeliveryStage::*;
        let project = store
            .upsert_project("github.com/reyemtech/axle", "axle", T0)
            .await
            .unwrap();
        let stages = [InPr, Merged, Released];
        settings(&*store, &project, &stages, T0).await;

        // This is the persisted shape left by a task that reached Released before the
        // completion side effect was applied.
        let task = delivering_task(&*store, &raw, project.id, Released, Some(122)).await;
        let mut delivery = store
            .get_project_delivery(project.id)
            .await
            .unwrap()
            .unwrap();
        delivery.updated_at = T1;
        let first = store
            .set_project_delivery(&delivery, None, None)
            .await
            .unwrap();
        assert_eq!(first.moved.iter().map(|t| t.id).collect::<Vec<_>>(), [task]);
        let done = store.get_task(task).await.unwrap().unwrap();
        assert_eq!(done.status, TaskStatus::Done);
        assert_eq!(done.delivery_stage, Some(Released));
        assert_eq!(done.done_at, Some(T1));
        let events = store.task_events(task).await.unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|e| e.kind == TaskEventKind::Delivered)
                .count(),
            1
        );

        // Repeating the reconciliation is a no-op with no duplicate completion event.
        delivery.updated_at = T2;
        let second = store
            .set_project_delivery(&delivery, None, None)
            .await
            .unwrap();
        assert!(second.moved.is_empty());
        assert_eq!(
            store
                .task_events(task)
                .await
                .unwrap()
                .iter()
                .filter(|e| e.kind == TaskEventKind::Delivered)
                .count(),
            1
        );
    }
);

store_matrix_raw!(
    reconcile_uses_settings_updated_after_poller_enumeration,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        use DeliveryStage::*;
        let project = store
            .upsert_project("github.com/reyemtech/axle", "axle", T0)
            .await
            .unwrap();
        let mut initial = ProjectDelivery::defaults(&project, T0);
        initial.stages = vec![InPr, Merged];
        store
            .set_project_delivery(&initial, None, None)
            .await
            .unwrap();
        let task = delivering_task(&*store, &raw, project.id, Merged, Some(123)).await;

        // The poller's initial enumeration sees Merged as the last stage.
        let pausing = common::pausing_store::PausingStore::new(store.clone());
        let enumerated = pausing.list_project_delivery().await.unwrap();
        assert_eq!(enumerated[0].stages, [InPr, Merged]);

        let paused = pausing.pause_at("reconcile_project_delivery");
        let reconciliation = {
            let pausing = pausing.clone();
            tokio::spawn(async move {
                pausing
                    .reconcile_project_delivery(project.id, T2, None)
                    .await
            })
        };
        let mut paused = paused;
        paused.reached().await;

        // The human changes the final stage to Released after enumeration but before the
        // reconciliation enters its store transaction.
        let mut current = initial;
        current.stages = vec![InPr, Merged, Released];
        current.updated_at = T1;
        store
            .set_project_delivery(&current, None, None)
            .await
            .unwrap();
        paused.resume();
        reconciliation.await.unwrap().unwrap();

        assert_eq!(
            store.get_project_delivery(project.id).await.unwrap(),
            Some(current)
        );
        let still_delivering = store.get_task(task).await.unwrap().unwrap();
        assert_eq!(still_delivering.status, TaskStatus::Delivering);
        assert_eq!(still_delivering.delivery_stage, Some(Merged));
        assert_eq!(still_delivering.done_at, None);
    }
);

store_matrix_raw!(
    enabling_stages_reopens_nothing,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        use DeliveryStage::*;
        let project = store
            .upsert_project("github.com/reyemtech/axle", "axle", T0)
            .await
            .unwrap();
        settings(&*store, &project, &[InPr, Merged, Released], T0).await;
        let id = delivering_task(&*store, &raw, project.id, Merged, Some(12)).await;
        assert_eq!(
            settings(&*store, &project, &[InPr, Merged], T1).await.len(),
            1
        );
        let done = store.get_task(id).await.unwrap().unwrap();
        assert_eq!(done.done_at, Some(T1));

        assert!(
            settings(&*store, &project, &[InPr, Merged, Released, Deployed], T2)
                .await
                .is_empty()
        );
        assert_eq!(store.get_task(id).await.unwrap().unwrap(), done);
    }
);

// ---- PR links, completion and the parent rule ----

const PROJECT: &str = "github.com/reyemtech/axle";
const T3: time::OffsetDateTime = datetime!(2026-11-28 12:00 UTC);

/// A project with one agent session that creates and claims tasks through the service.
struct Fx {
    store: Arc<dyn Store>,
    svc: TaskService,
    owner: Resolved,
    project: Project,
}

impl Fx {
    async fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let svc = TaskService::new(
            store.clone(),
            clock.clone(),
            time::Duration::minutes(15),
            time::Duration::hours(2),
            time::Duration::seconds(90),
        );
        let owner = IdentityService::resolve(
            &*store,
            &*clock,
            IdentityInput {
                project_key: Some(PROJECT.into()),
                host: "mac".into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: common::token(&*store).await,
                folder: None,
            },
        )
        .await
        .unwrap();
        let project = owner.project.clone().unwrap();
        Fx {
            store,
            svc,
            owner,
            project,
        }
    }

    /// A task (a child of `parent` when set) claimed by the owner.
    async fn claimed(&self, title: &str, parent: Option<TaskId>) -> Task {
        let task = self
            .svc
            .create(
                Caller::Agent(&self.owner),
                NewTask {
                    project_id: self.project.id,
                    parent_id: parent,
                    title: title.into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        self.svc.claim(&self.owner, task.id).await.unwrap();
        self.store.get_task(task.id).await.unwrap().unwrap()
    }

    async fn stages(&self, stages: &[DeliveryStage]) -> Vec<Task> {
        settings(&*self.store, &self.project, stages, T0).await
    }

    fn link_req(&self, task: TaskId, n: i64) -> LinkPrRequest {
        LinkPrRequest {
            task,
            pr: pr(n, PrLinkedBy::Agent),
            actor: Actor::Agent(self.owner.agent.id, self.owner.session.id),
            token: Some(self.owner.session.token_id),
            now: T1,
        }
    }

    async fn link(&self, task: TaskId, n: i64) -> LinkOutcome {
        self.store.link_pr(&self.link_req(task, n)).await.unwrap()
    }

    /// The owner's `task_complete` write at `at`, with `link` from its links.
    fn complete_req(
        &self,
        task: TaskId,
        at: time::OffsetDateTime,
        link: Option<NewTaskPr>,
    ) -> CompleteRequest {
        CompleteRequest {
            transition: TransitionRequest {
                end_live_run: false,
                task,
                from: vec![TaskStatus::Claimed, TaskStatus::Review],
                to: Some(TaskStatus::Done),
                owner: Some(self.owner.session.id),
                lease: LeaseUpdate::Clear,
                clear_owner: false,
                now: at,
                token: Some(self.owner.session.token_id),
                event: TaskEvent {
                    id: Uuid::now_v7(),
                    task_id: task,
                    at,
                    actor: Actor::Agent(self.owner.agent.id, self.owner.session.id),
                    kind: TaskEventKind::Done,
                    note: Some("shipped".into()),
                    payload: Some(serde_json::json!({ "summary": "shipped" })),
                },
                plan_from: None,
                plan_to: None,
                message: None,
                latest_plan: None,
                archive_plans: false,
                block: None,
                unblock: None,
                lease_epoch: None,
                version: None,
                sanctioned: None,
                plan_only: None,
            },
            link,
            push_head: None,
            child_specs: None,
            released_only: false,
        }
    }

    async fn complete(&self, task: TaskId, at: time::OffsetDateTime) -> (Task, CompletionTarget) {
        let done = self
            .store
            .complete_task(&self.complete_req(task, at, None))
            .await
            .unwrap()
            .expect("completion applies");
        (done.transitioned.task, done.target)
    }

    /// A human-driven `delivering → done` (what Mark done does), through `transition_task`.
    async fn deliver(&self, task: TaskId, at: time::OffsetDateTime) -> Task {
        self.store
            .transition_task(&TransitionRequest {
                end_live_run: false,
                task,
                from: vec![TaskStatus::Delivering],
                to: Some(TaskStatus::Done),
                owner: None,
                lease: LeaseUpdate::Keep,
                clear_owner: false,
                now: at,
                token: None,
                event: TaskEvent {
                    id: Uuid::now_v7(),
                    task_id: task,
                    at,
                    actor: Actor::Human,
                    kind: TaskEventKind::Delivered,
                    note: Some("marked done by the human".into()),
                    payload: None,
                },
                plan_from: None,
                plan_to: None,
                message: None,
                latest_plan: None,
                archive_plans: false,
                block: None,
                unblock: None,
                lease_epoch: None,
                version: None,
                sanctioned: None,
                plan_only: None,
            })
            .await
            .unwrap()
            .expect("delivering task")
            .task
    }

    async fn get(&self, id: TaskId) -> Task {
        self.store.get_task(id).await.unwrap().unwrap()
    }

    async fn kinds(&self, id: TaskId) -> Vec<TaskEventKind> {
        self.store
            .task_events(id)
            .await
            .unwrap()
            .iter()
            .map(|e| e.kind)
            .collect()
    }
}

fn pr(n: i64, linked_by: PrLinkedBy) -> NewTaskPr {
    NewTaskPr {
        repo: "reyemtech/axle".into(),
        number: Some(n),
        url: format!("https://github.com/reyemtech/axle/pull/{n}"),
        linked_by,
        project_id: None,
    }
}

/// What a signal moving the task's own PR to `stage` writes (raw: `advance_stage` is later):
/// the `task_stages` row, the task's own stage, and `delivery_stage`.
async fn set_stage(raw: &common::RawDb, task: TaskId, stage: DeliveryStage) {
    raw.execute(&format!(
        "UPDATE tasks SET delivery_stage = '{stage}' WHERE id = '{task}'"
    ))
    .await;
    reach_stage(raw, task, stage).await;
}

/// Records only the `task_stages` row (the task's own stage), leaving `delivery_stage`.
async fn reach_stage(raw: &common::RawDb, task: TaskId, stage: DeliveryStage) {
    raw.execute(&format!(
        "INSERT INTO task_stages (task_id, stage, reached_at)
         VALUES ('{task}', '{stage}', '2026-11-28T09:30:00.000000Z')
         ON CONFLICT (task_id, stage) DO NOTHING"
    ))
    .await;
}

fn last_of(events: &[TaskEvent], kind: TaskEventKind) -> TaskEvent {
    events
        .iter()
        .rev()
        .find(|e| e.kind == kind)
        .cloned()
        .unwrap_or_else(|| panic!("no {kind} event"))
}

store_matrix!(link_and_append, |store: Arc<dyn Store>| async move {
    let fx = Fx::new(store).await;
    let task = fx.claimed("ship", None).await;

    let LinkOutcome::Linked { task: linked, .. } = fx.link(task.id, 12).await else {
        panic!("expected Linked");
    };
    assert_eq!(linked.delivery_stage, Some(DeliveryStage::InPr));
    assert_eq!(linked.version, task.version + 1);
    assert_eq!(linked.updated_at, T1);
    assert_eq!(linked, fx.get(task.id).await);
    let events = fx.store.task_events(task.id).await.unwrap();
    let ev = last_of(&events, TaskEventKind::PrLinked);
    assert_eq!(
        ev.payload,
        Some(serde_json::json!({ "url": "https://github.com/reyemtech/axle/pull/12" }))
    );
    let stored = fx.store.task_pr(task.id).await.unwrap().unwrap();
    assert_eq!(stored.number, Some(12));
    assert_eq!(stored.linked_by, PrLinkedBy::Agent);
    assert_eq!(stored.project_id, fx.project.id);

    // The same PR again changes nothing.
    assert_eq!(
        fx.link(task.id, 12).await,
        LinkOutcome::Unchanged(linked.clone())
    );

    // A second PR adds to the stack: both rows stay, the task's current PR is the new one.
    let LinkOutcome::Linked {
        task: relinked,
        position,
        of,
    } = fx.link(task.id, 13).await
    else {
        panic!("expected Linked");
    };
    assert_eq!((position, of), (2, 2));
    assert_eq!(relinked.delivery_stage, Some(DeliveryStage::InPr));
    assert_eq!(relinked.version, linked.version + 1);
    let ev = last_of(
        &fx.store.task_events(task.id).await.unwrap(),
        TaskEventKind::PrLinked,
    );
    assert_eq!(
        ev.payload,
        Some(serde_json::json!({ "url": "https://github.com/reyemtech/axle/pull/13" }))
    );
    assert_eq!(
        fx.store.task_pr(task.id).await.unwrap().unwrap().number,
        Some(13)
    );
    let stages = fx.store.task_stages(task.id).await.unwrap();
    assert_eq!(stages.len(), 1);
    assert_eq!(stages[0].stage, DeliveryStage::InPr);
    assert_eq!(stages[0].reached_at, T1);
    assert!(!stages[0].implied);
    // Both PRs stay the task's: another task cannot take either.
    let other = fx.claimed("other", None).await;
    assert_eq!(fx.link(other.id, 12).await, LinkOutcome::TakenBy(task.id));
    let both = fx.store.task_prs(&[task.id, other.id]).await.unwrap();
    let numbers: Vec<_> = both.iter().map(|p| p.number).collect();
    assert_eq!(numbers, vec![Some(12), Some(13)]);
});

store_matrix!(link_uniqueness, |store: Arc<dyn Store>| async move {
    let fx = Fx::new(store).await;
    let a = fx.claimed("a", None).await;
    let b = fx.claimed("b", None).await;
    assert!(matches!(
        fx.link(a.id, 12).await,
        LinkOutcome::Linked { .. }
    ));
    assert_eq!(fx.link(b.id, 12).await, LinkOutcome::TakenBy(a.id));
    // The same URL without a number is the same PR.
    let mut req = fx.link_req(b.id, 12);
    req.pr.number = None;
    assert_eq!(
        fx.store.link_pr(&req).await.unwrap(),
        LinkOutcome::TakenBy(a.id)
    );
    assert_eq!(fx.store.task_pr(b.id).await.unwrap(), None);
    assert_eq!(fx.get(b.id).await, b);

    // Cancelled tasks are closed to links; unknown tasks are not found.
    fx.svc.cancel(Caller::Human, a.id).await.unwrap();
    assert_eq!(
        fx.link(a.id, 14).await,
        LinkOutcome::Closed(TaskStatus::Cancelled)
    );
    assert_eq!(fx.link(TaskId::new(), 15).await, LinkOutcome::NotFound);
});

store_matrix!(link_and_transition_apply_together, |store: Arc<
    dyn Store,
>| async move {
    let fx = Fx::new(store).await;
    let a = fx.claimed("a", None).await;
    let b = fx.claimed("b", None).await;
    // `claimed → review` by the owner, written with a link.
    let review = |task: TaskId, from: Vec<TaskStatus>| {
        let mut t = fx.complete_req(task, T2, None).transition;
        t.from = from;
        t.to = Some(TaskStatus::Review);
        t.event.kind = TaskEventKind::Review;
        t.event.payload = None;
        t
    };

    // The transition's guard misses: the link is rolled back with it.
    let missed = fx
        .store
        .link_pr_and_transition(
            &fx.link_req(a.id, 12),
            &review(a.id, vec![TaskStatus::Blocked]),
        )
        .await
        .unwrap();
    assert!(matches!(missed, LinkedTransition::Missed), "{missed:?}");
    assert_eq!(fx.store.task_pr(a.id).await.unwrap(), None);
    assert_eq!(fx.get(a.id).await, a);

    // Both apply: the PR is linked and the task is in review.
    let applied = fx
        .store
        .link_pr_and_transition(
            &fx.link_req(a.id, 12),
            &review(a.id, vec![TaskStatus::Claimed]),
        )
        .await
        .unwrap();
    let LinkedTransition::Applied { link, transitioned } = applied else {
        panic!("{applied:?}");
    };
    assert!(matches!(link, LinkOutcome::Linked { .. }), "{link:?}");
    assert_eq!(transitioned.task.status, TaskStatus::Review);
    assert_eq!(transitioned.task.delivery_stage, Some(DeliveryStage::InPr));
    assert_eq!(fx.get(a.id).await, transitioned.task);

    // A refused link changes no status.
    let refused = fx
        .store
        .link_pr_and_transition(
            &fx.link_req(b.id, 12),
            &review(b.id, vec![TaskStatus::Claimed]),
        )
        .await
        .unwrap();
    assert!(
        matches!(refused, LinkedTransition::LinkRefused(LinkOutcome::TakenBy(t)) if t == a.id),
        "{refused:?}"
    );
    assert_eq!(fx.get(b.id).await, b);
});

store_matrix!(
    link_race_has_one_winner,
    |store: Arc<dyn Store>| async move {
        let fx = Fx::new(store).await;
        let a = fx.claimed("a", None).await;
        let b = fx.claimed("b", None).await;
        let (ra, rb) = (fx.link_req(a.id, 40), fx.link_req(b.id, 40));
        let (x, y) = tokio::join!(fx.store.link_pr(&ra), fx.store.link_pr(&rb));
        let outcomes = [x.unwrap(), y.unwrap()];
        let linked = outcomes
            .iter()
            .filter(|o| matches!(o, LinkOutcome::Linked { .. }))
            .count();
        let taken = outcomes
            .iter()
            .filter(|o| matches!(o, LinkOutcome::TakenBy(_)))
            .count();
        assert_eq!((linked, taken), (1, 1), "{outcomes:?}");
    }
);

store_matrix!(
    subtask_link_and_unlink_racing_a_heartbeat_do_not_deadlock,
    |store: Arc<dyn Store>| async move {
        let fx = Fx::new(store).await;
        fx.stages(&[DeliveryStage::InPr, DeliveryStage::Merged])
            .await;
        let ttl = time::Duration::minutes(15);
        for round in 0..10 {
            // One session holds both: the heartbeat updates the parent and the child in one
            // statement, while linking the child locks the child, then its parent.
            let parent = fx.claimed("parent", None).await;
            let child = fx.claimed("child", Some(parent.id)).await;
            let req = fx.link_req(child.id, 300 + round);
            let session = fx.owner.session.id;
            let (linked, renewed) = tokio::join!(
                fx.store.link_pr(&req),
                fx.store.extend_session_leases(session, T0, ttl)
            );
            let linked = linked.unwrap_or_else(|e| panic!("round {round}: link: {e}"));
            assert!(matches!(linked, LinkOutcome::Linked { .. }), "{linked:?}");
            renewed.unwrap_or_else(|e| panic!("round {round}: heartbeat: {e}"));
            let (unlinked, renewed) = tokio::join!(
                fx.store
                    .unlink_pr(child.id, &req.pr.url, Actor::Human, None, T1),
                fx.store.extend_session_leases(session, T0, ttl)
            );
            let unlinked = unlinked.unwrap_or_else(|e| panic!("round {round}: unlink: {e}"));
            assert!(unlinked.is_some());
            renewed.unwrap_or_else(|e| panic!("round {round}: heartbeat: {e}"));
        }
    }
);

store_matrix_raw!(
    relink_refused_after_merge,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let fx = Fx::new(store).await;
        let task = fx.claimed("ship", None).await;
        fx.link(task.id, 12).await;
        set_stage(&raw, task.id, DeliveryStage::Merged).await;
        assert_eq!(
            fx.link(task.id, 13).await,
            LinkOutcome::AlreadyMerged { number: Some(12) }
        );
        assert_eq!(
            fx.store.task_pr(task.id).await.unwrap().unwrap().number,
            Some(12)
        );
    }
);

store_matrix!(fallback_appends_to_a_task_with_a_pr, |store: Arc<
    dyn Store,
>| async move {
    let fx = Fx::new(store).await;
    let task = fx.claimed("ship", None).await;
    fx.link(task.id, 12).await;
    let mut req = fx.link_req(task.id, 13);
    req.pr.linked_by = PrLinkedBy::BranchMatch;
    assert!(matches!(
        fx.store.link_pr(&req).await.unwrap(),
        LinkOutcome::Linked {
            position: 2,
            of: 2,
            ..
        }
    ));
    let prs = fx.store.task_prs(&[task.id]).await.unwrap();
    let links: Vec<_> = prs.iter().map(|p| (p.number, p.linked_by)).collect();
    assert_eq!(
        links,
        vec![
            (Some(12), PrLinkedBy::Agent),
            (Some(13), PrLinkedBy::BranchMatch)
        ]
    );
    // A PR linked anywhere is never moved by the fallback.
    let other = fx.claimed("other", None).await;
    let mut req = fx.link_req(other.id, 13);
    req.pr.linked_by = PrLinkedBy::BranchMatch;
    assert_eq!(
        fx.store.link_pr(&req).await.unwrap(),
        LinkOutcome::TakenBy(task.id)
    );
});

store_matrix_raw!(
    unlink_rules,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        use DeliveryStage::*;
        let fx = Fx::new(store).await;
        fx.stages(&[InPr, Merged]).await;
        let unlink = |id: TaskId| {
            let store = fx.store.clone();
            async move {
                let url = store.task_pr(id).await.unwrap().map(|p| p.url);
                let url = url.unwrap_or_default();
                store
                    .unlink_pr(id, &url, Actor::Human, None, T3)
                    .await
                    .unwrap()
            }
        };

        let delivering = fx.claimed("delivering", None).await;
        fx.link(delivering.id, 12).await;
        fx.complete(delivering.id, T2).await;
        assert_eq!(unlink(delivering.id).await, None);
        assert!(fx.store.task_pr(delivering.id).await.unwrap().is_some());

        let merged = fx.claimed("merged", None).await;
        fx.link(merged.id, 13).await;
        set_stage(&raw, merged.id, Merged).await;
        assert_eq!(unlink(merged.id).await, None);

        let review = fx.claimed("review", None).await;
        fx.link(review.id, 14).await;
        fx.svc.to_review(&fx.owner, review.id, None).await.unwrap();
        let before = fx.get(review.id).await;
        let pr = fx.store.task_pr(review.id).await.unwrap().unwrap();
        assert_eq!(unlink(review.id).await, Some(pr));
        let after = fx.get(review.id).await;
        assert_eq!(after.status, TaskStatus::Review);
        assert_eq!(after.delivery_stage, None);
        assert_eq!(after.version, before.version + 1);
        assert_eq!(after.updated_at, T3);
        assert_eq!(fx.store.task_pr(review.id).await.unwrap(), None);
        let ev = last_of(
            &fx.store.task_events(review.id).await.unwrap(),
            TaskEventKind::PrUnlinked,
        );
        assert_eq!(ev.actor, Actor::Human);
        assert_eq!(
            ev.payload,
            Some(serde_json::json!({
                "previous_url": "https://github.com/reyemtech/axle/pull/14",
            }))
        );
        // Nothing left to unlink.
        assert_eq!(unlink(review.id).await, None);
    }
);

store_matrix!(complete_without_stages_is_unchanged, |store: Arc<
    dyn Store,
>| async move {
    let fx = Fx::new(store).await;
    let task = fx.claimed("ship", None).await;
    let (done, target) = fx.complete(task.id, T2).await;
    assert_eq!(target, CompletionTarget::Done);
    assert_eq!(done.status, TaskStatus::Done);
    assert_eq!(done.done_at, Some(T2));
    assert_eq!(done.updated_at, T2);
    assert_eq!(done.version, task.version + 1);
    assert_eq!(done.lease_expires_at, None);
    assert_eq!(done.owner_session_id, Some(fx.owner.session.id));
    assert_eq!(done.delivery_stage, None);
    assert_eq!(done, fx.get(task.id).await);
    let ev = last_of(
        &fx.store.task_events(task.id).await.unwrap(),
        TaskEventKind::Done,
    );
    assert_eq!(ev.note.as_deref(), Some("shipped"));
    assert_eq!(
        ev.payload,
        Some(serde_json::json!({ "summary": "shipped" }))
    );
    // The guard still holds: a done task does not complete again.
    assert!(
        fx.store
            .complete_task(&fx.complete_req(task.id, T3, None))
            .await
            .unwrap()
            .is_none()
    );
});

store_matrix_raw!(
    complete_table,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        use DeliveryStage::*;
        let fx = Fx::new(store).await;
        fx.stages(&[InPr, Merged]).await;

        // Stages on, no PR: the task skips the stages.
        let bare = fx.claimed("bare", None).await;
        let (done, target) = fx.complete(bare.id, T2).await;
        assert_eq!(target, CompletionTarget::Done);
        assert_eq!(done.status, TaskStatus::Done);
        assert_eq!(done.done_at, Some(T2));

        // A PR: delivering at In PR, no done_at yet.
        let with_pr = fx.claimed("with pr", None).await;
        fx.link(with_pr.id, 12).await;
        let (delivering, target) = fx.complete(with_pr.id, T2).await;
        assert_eq!(target, CompletionTarget::Delivering(InPr));
        assert_eq!(delivering.status, TaskStatus::Delivering);
        assert_eq!(delivering.delivery_stage, Some(InPr));
        assert_eq!(delivering.done_at, None);
        assert_eq!(delivering.acked_at, None);
        assert_eq!(delivering.lease_expires_at, None);
        assert_eq!(delivering.owner_agent_id, Some(fx.owner.agent.id));
        assert_eq!(delivering, fx.get(with_pr.id).await);
        let ev = last_of(
            &fx.store.task_events(with_pr.id).await.unwrap(),
            TaskEventKind::Done,
        );
        assert_eq!(ev.note.as_deref(), Some("shipped"));
        assert_eq!(
            ev.payload,
            Some(serde_json::json!({ "summary": "shipped", "delivering": "in_pr" }))
        );

        // The PR already merged and the project stops at Merged: straight to done.
        let merged = fx.claimed("merged", None).await;
        fx.link(merged.id, 13).await;
        set_stage(&raw, merged.id, Merged).await;
        let (done, target) = fx.complete(merged.id, T2).await;
        assert_eq!(target, CompletionTarget::Done);
        assert_eq!(done.status, TaskStatus::Done);
        assert_eq!(done.done_at, Some(T2));
        assert_eq!(done.delivery_stage, Some(Merged));
    }
);

store_matrix!(
    complete_links_first_pr,
    |store: Arc<dyn Store>| async move {
        use DeliveryStage::*;
        let fx = Fx::new(store).await;
        fx.stages(&[InPr, Merged]).await;
        let link = || Some(pr(30, PrLinkedBy::CompleteLinks));

        // A guard miss writes nothing, not even the link.
        let task = fx.claimed("ship", None).await;
        let mut wrong = fx.complete_req(task.id, T2, link());
        wrong.transition.owner = Some(SessionId::new());
        assert!(fx.store.complete_task(&wrong).await.unwrap().is_none());
        assert_eq!(fx.store.task_pr(task.id).await.unwrap(), None);
        assert_eq!(fx.get(task.id).await, task);

        let done = fx
            .store
            .complete_task(&fx.complete_req(task.id, T2, link()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done.target, CompletionTarget::Delivering(InPr));
        assert_eq!(done.transitioned.task.status, TaskStatus::Delivering);
        assert_eq!(done.transitioned.task.delivery_stage, Some(InPr));
        let linked = fx.store.task_pr(task.id).await.unwrap().unwrap();
        assert_eq!(linked.number, Some(30));
        assert_eq!(linked.linked_by, PrLinkedBy::CompleteLinks);
        assert_eq!(fx.store.task_stages(task.id).await.unwrap().len(), 1);
        let kinds = fx.kinds(task.id).await;
        assert!(kinds.contains(&TaskEventKind::PrLinked), "{kinds:?}");
        assert!(kinds.contains(&TaskEventKind::Done), "{kinds:?}");

        // The same PR on another task is taken: skipped, and that task is simply done.
        let other = fx.claimed("other", None).await;
        let done = fx
            .store
            .complete_task(&fx.complete_req(other.id, T2, link()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done.target, CompletionTarget::Done);
        assert_eq!(done.transitioned.task.status, TaskStatus::Done);
        assert_eq!(fx.store.task_pr(other.id).await.unwrap(), None);
        assert!(!fx.kinds(other.id).await.contains(&TaskEventKind::PrLinked));

        // A task with a PR keeps it; the completion's link is ignored.
        let third = fx.claimed("third", None).await;
        fx.link(third.id, 31).await;
        fx.store
            .complete_task(&fx.complete_req(third.id, T2, Some(pr(32, PrLinkedBy::CompleteLinks))))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            fx.store.task_pr(third.id).await.unwrap().unwrap().number,
            Some(31)
        );
    }
);

store_matrix_raw!(
    parent_follows_minimum_child,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        use DeliveryStage::*;
        let fx = Fx::new(store).await;
        fx.stages(&DeliveryStage::ALL).await;
        let parent = fx.claimed("parent", None).await;
        let released = fx.claimed("released", Some(parent.id)).await;
        let merged = fx.claimed("merged", Some(parent.id)).await;
        let cancelled = fx.claimed("cancelled", Some(parent.id)).await;

        fx.link(released.id, 21).await;
        set_stage(&raw, released.id, Released).await;
        assert_eq!(
            fx.complete(released.id, T1).await.1,
            CompletionTarget::Delivering(Released)
        );
        fx.link(merged.id, 22).await;
        set_stage(&raw, merged.id, Merged).await;
        assert_eq!(
            fx.complete(merged.id, T1).await.1,
            CompletionTarget::Delivering(Merged)
        );
        fx.svc.cancel(Caller::Human, cancelled.id).await.unwrap();
        // Delivering children are still open: no children_complete, the parent stays claimed.
        assert_eq!(fx.get(parent.id).await.status, TaskStatus::Claimed);
        assert!(
            !fx.kinds(parent.id)
                .await
                .contains(&TaskEventKind::ChildrenComplete)
        );

        let (p, target) = fx.complete(parent.id, T2).await;
        assert_eq!(target, CompletionTarget::Delivering(Merged));
        assert_eq!(p.status, TaskStatus::Delivering);
        assert_eq!(p.delivery_stage, Some(Merged));
        assert_eq!(p.done_at, None);

        // The Merged child finishes: the parent moves forward to the slowest one left,
        // Released, and that delivering child holds it back from done.
        fx.deliver(merged.id, T2).await;
        let p = fx.get(parent.id).await;
        assert_eq!(p.status, TaskStatus::Delivering);
        assert_eq!(p.delivery_stage, Some(Released));
        assert_eq!(p.done_at, None);
        let events = fx.store.task_events(parent.id).await.unwrap();
        let reached = last_of(&events, TaskEventKind::StageReached);
        assert_eq!(
            reached.payload,
            Some(serde_json::json!({ "stage": "released" }))
        );
        assert!(events.iter().any(|e| e.kind == TaskEventKind::ChildDone));

        // The last child finishes: the parent is done, with done_at.
        fx.deliver(released.id, T3).await;
        let p = fx.get(parent.id).await;
        assert_eq!(p.status, TaskStatus::Done);
        assert_eq!(p.done_at, Some(T3));
        assert_eq!(p.updated_at, T3);
        let delivered = last_of(
            &fx.store.task_events(parent.id).await.unwrap(),
            TaskEventKind::Delivered,
        );
        assert_eq!(delivered.at, T3);
        assert_eq!(delivered.actor, Actor::Human);
        // A delivering parent records no children_complete.
        let kinds = fx.kinds(parent.id).await;
        assert!(!kinds.contains(&TaskEventKind::ChildrenComplete));
        // Exactly one child_done per delivering child: completing into `delivering` does not
        // bubble, the later `delivered` does.
        let count = |k: TaskEventKind| kinds.iter().filter(|e| **e == k).count();
        assert_eq!(count(TaskEventKind::ChildDone), 2, "{kinds:?}");
        assert_eq!(count(TaskEventKind::ChildCancelled), 1, "{kinds:?}");
    }
);

store_matrix!(
    settings_save_racing_a_child_change_does_not_deadlock,
    |store: Arc<dyn Store>| async move {
        use DeliveryStage::*;
        let fx = Fx::new(store).await;
        fx.stages(&[InPr, Merged, Released]).await;
        for round in 0..10 {
            let parent = fx.claimed("parent", None).await;
            let a = fx.claimed("a", Some(parent.id)).await;
            let b = fx.claimed("b", Some(parent.id)).await;
            fx.link(a.id, 200 + 2 * round).await;
            fx.link(b.id, 201 + 2 * round).await;
            fx.complete(a.id, T1).await;
            fx.complete(b.id, T1).await;
            fx.complete(parent.id, T1).await;
            // The save locks every delivering row (children first); the child change locks
            // the child, then the parent. Both must succeed.
            let mut d = ProjectDelivery::defaults(&fx.project, T2);
            d.stages = vec![InPr, Merged, Released];
            let (saved, _) = tokio::join!(
                fx.store.set_project_delivery(&d, None, None),
                fx.deliver(a.id, T2)
            );
            saved.unwrap_or_else(|e| panic!("round {round}: {e}"));
            assert_eq!(fx.get(parent.id).await.status, TaskStatus::Delivering);
        }
    }
);

store_matrix!(
    siblings_finishing_together_finish_the_parent_once,
    |store: Arc<dyn Store>| async move {
        use DeliveryStage::*;
        let fx = Fx::new(store).await;
        fx.stages(&[InPr, Merged]).await;
        for round in 0..5 {
            let parent = fx.claimed("parent", None).await;
            let a = fx.claimed("a", Some(parent.id)).await;
            let b = fx.claimed("b", Some(parent.id)).await;
            fx.link(a.id, 100 + 2 * round).await;
            fx.link(b.id, 101 + 2 * round).await;
            fx.complete(a.id, T1).await;
            fx.complete(b.id, T1).await;
            fx.complete(parent.id, T1).await;
            // Each child's transaction reads its sibling under the parent's lock, so the last
            // to commit always sees both done.
            tokio::join!(fx.deliver(a.id, T2), fx.deliver(b.id, T2));
            let p = fx.get(parent.id).await;
            assert_eq!(p.status, TaskStatus::Done, "round {round}");
            let delivered = fx
                .kinds(parent.id)
                .await
                .iter()
                .filter(|k| **k == TaskEventKind::Delivered)
                .count();
            assert_eq!(delivered, 1, "round {round}");
        }
    }
);

store_matrix_raw!(
    delivering_parent_links_its_own_pr,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        use DeliveryStage::*;
        let fx = Fx::new(store).await;
        fx.stages(&[InPr, Merged, Released]).await;
        let parent = fx.claimed("parent", None).await;
        let child = fx.claimed("child", Some(parent.id)).await;
        fx.link(child.id, 80).await;
        set_stage(&raw, child.id, Merged).await;
        fx.complete(child.id, T1).await;
        let (p, _) = fx.complete(parent.id, T1).await;
        // Shown at the child's Merged, but the parent itself has reached nothing.
        assert_eq!(p.delivery_stage, Some(Merged));

        // Its own PR is not refused as "already merged" by the derived stage.
        let LinkOutcome::Linked { task: linked, .. } = fx.link(parent.id, 81).await else {
            panic!("expected Linked");
        };
        // The recompute is forward only: the shown stage is not lowered to In PR.
        assert_eq!(linked.status, TaskStatus::Delivering);
        assert_eq!(linked.delivery_stage, Some(Merged));
        assert_eq!(linked, fx.get(parent.id).await);

        // Its own PR (In PR) now holds it back after the child is done.
        fx.deliver(child.id, T2).await;
        let p = fx.get(parent.id).await;
        assert_eq!(p.status, TaskStatus::Delivering);
        assert_eq!(p.delivery_stage, Some(Merged));
    }
);

store_matrix_raw!(
    parent_own_stage_comes_from_task_stages,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        use DeliveryStage::*;
        let fx = Fx::new(store).await;
        fx.stages(&DeliveryStage::ALL).await;
        let parent = fx.claimed("parent", None).await;
        let child = fx.claimed("child", Some(parent.id)).await;
        fx.link(parent.id, 90).await;
        // Only the task_stages row: `delivery_stage` stays In PR.
        reach_stage(&raw, parent.id, Released).await;
        assert_eq!(fx.get(parent.id).await.delivery_stage, Some(InPr));
        fx.link(child.id, 91).await;
        set_stage(&raw, child.id, Merged).await;
        fx.complete(child.id, T1).await;
        // The minimum of its own Released (from task_stages) and the child's Merged.
        let (p, target) = fx.complete(parent.id, T1).await;
        assert_eq!(target, CompletionTarget::Delivering(Merged));
        assert_eq!(p.delivery_stage, Some(Merged));

        // The child is done: the parent moves forward to its own Released, read from
        // task_stages (its delivery_stage says Merged), and waits for Deployed.
        fx.deliver(child.id, T2).await;
        let p = fx.get(parent.id).await;
        assert_eq!(p.status, TaskStatus::Delivering);
        assert_eq!(p.delivery_stage, Some(Released));

        // A task_stages row alone (no delivery_stage write) is the own stage too.
        reach_stage(&raw, parent.id, Deployed).await;
        assert_eq!(
            fx.link(parent.id, 92).await,
            LinkOutcome::AlreadyMerged { number: Some(90) }
        );
    }
);

store_matrix!(parent_with_pr_is_held_by_its_own_stage, |store: Arc<
    dyn Store,
>| async move {
    use DeliveryStage::*;
    let fx = Fx::new(store).await;
    fx.stages(&[InPr, Merged]).await;
    let parent = fx.claimed("parent", None).await;
    let child = fx.claimed("child", Some(parent.id)).await;
    fx.link(parent.id, 50).await;
    fx.link(child.id, 51).await;
    fx.complete(child.id, T1).await;
    assert_eq!(
        fx.complete(parent.id, T1).await.1,
        CompletionTarget::Delivering(InPr)
    );
    // Every child done, but the parent's own PR is only In PR.
    fx.deliver(child.id, T2).await;
    let p = fx.get(parent.id).await;
    assert_eq!(p.status, TaskStatus::Delivering);
    assert_eq!(p.delivery_stage, Some(InPr));
});

store_matrix_raw!(
    parent_waits_for_child_in_other_project,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        use DeliveryStage::*;
        let fx = Fx::new(store).await;
        fx.stages(&[InPr, Merged]).await;
        let other = fx
            .store
            .upsert_project("github.com/reyemtech/other", "other", T0)
            .await
            .unwrap();
        settings(&*fx.store, &other, &DeliveryStage::ALL, T0).await;
        let parent = fx.claimed("parent", None).await;
        let child = fx.claimed("child", Some(parent.id)).await;
        fx.link(child.id, 60).await;
        // The child lives in the other project, which delivers up to Deployed.
        raw.execute(&format!(
            "UPDATE tasks SET project_id = '{}' WHERE id = '{}'",
            other.id, child.id
        ))
        .await;
        fx.complete(child.id, T1).await;
        set_stage(&raw, child.id, Released).await;

        // Released is past the parent project's last stage, but the child still delivers.
        let (p, target) = fx.complete(parent.id, T2).await;
        assert_eq!(target, CompletionTarget::Delivering(Released));
        assert_eq!(p.status, TaskStatus::Delivering);
        assert_eq!(p.done_at, None);

        // The child reaching done finishes the parent.
        fx.deliver(child.id, T3).await;
        let p = fx.get(parent.id).await;
        assert_eq!(p.status, TaskStatus::Done);
        assert_eq!(p.done_at, Some(T3));
    }
);

// A done parent that inherited a stage past its project's last one from a child in another
// project still follows a late link of its own: its own PR has not merged.
// An active task already at its project's last stage stays followed, as
// `delivery_in_flight` keeps it, past the settled window: its PR's repository (here another
// project's) is still read for CI and reviews.
store_matrix!(active_task_at_last_stage_stays_followed, |store: Arc<
    dyn Store,
>| async move {
    use DeliveryStage::*;
    let fx = Fx::new(store.clone()).await;
    fx.stages(&[InPr]).await;
    let other = fx
        .store
        .upsert_project("github.com/reyemtech/other", "other", T0)
        .await
        .unwrap();
    let task = fx.claimed("work", None).await;
    let mut req = fx.link_req(task.id, 70);
    req.pr.repo = "reyemtech/other".into();
    req.pr.url = "https://github.com/reyemtech/other/pull/70".into();
    req.pr.project_id = Some(other.id);
    assert!(matches!(
        store.link_pr(&req).await.unwrap(),
        LinkOutcome::Linked { .. }
    ));
    let t = fx.get(task.id).await;
    assert_eq!(t.status, TaskStatus::Claimed);
    assert_eq!(t.delivery_stage, Some(InPr), "at its last stage at once");
    assert!(
        store
            .delivery_in_flight()
            .await
            .unwrap()
            .iter()
            .any(|f| f.task.id == task.id),
        "the active task is in flight"
    );
    assert!(
        store
            .followed_pr_repos(T3 + time::Duration::hours(1))
            .await
            .unwrap()
            .contains(&(other.id, "reyemtech/other".to_string())),
        "its PR's repository stays followed past the settled window"
    );
});

store_matrix_raw!(
    late_link_followed_past_inherited_stage,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        use DeliveryStage::*;
        let fx = Fx::new(store.clone()).await;
        fx.stages(&[InPr, Merged]).await;
        let other = fx
            .store
            .upsert_project("github.com/reyemtech/other", "other", T0)
            .await
            .unwrap();
        settings(&*fx.store, &other, &DeliveryStage::ALL, T0).await;
        let parent = fx.claimed("parent", None).await;
        let child = fx.claimed("child", Some(parent.id)).await;
        fx.link(child.id, 60).await;
        raw.execute(&format!(
            "UPDATE tasks SET project_id = '{}' WHERE id = '{}'",
            other.id, child.id
        ))
        .await;
        fx.complete(child.id, T1).await;
        set_stage(&raw, child.id, Released).await;
        fx.complete(parent.id, T2).await;
        fx.deliver(child.id, T3).await;
        let p = fx.get(parent.id).await;
        assert_eq!(p.status, TaskStatus::Done);
        assert!(p.delivery_stage >= Some(Merged), "{:?}", p.delivery_stage);

        let late = T3 + time::Duration::minutes(5);
        let mut req = fx.link_req(parent.id, 61);
        req.now = late;
        assert!(matches!(
            store.link_pr(&req).await.unwrap(),
            LinkOutcome::Linked { .. }
        ));
        assert!(
            store
                .delivery_in_flight()
                .await
                .unwrap()
                .iter()
                .any(|f| f.task.id == parent.id && f.pr.number == Some(61)),
            "the late link is in flight"
        );
        assert!(
            store
                .followed_pr_repos(late + time::Duration::hours(1))
                .await
                .unwrap()
                .contains(&(fx.project.id, "reyemtech/axle".to_string())),
            "its repository is read past the settled window"
        );
        let row = store
            .delivery_in_flight()
            .await
            .unwrap()
            .into_iter()
            .find(|f| f.task.id == parent.id)
            .unwrap();
        assert_eq!(
            row.task.delivery_stage,
            Some(InPr),
            "followed from its own stage"
        );

        // Its merge is recorded although the stage it shows is already past Merged.
        let shown = p.delivery_stage;
        let merged = fx
            .advance(parent.id, Merged, late + time::Duration::minutes(5))
            .await
            .expect("the late link's merge moves the done parent");
        assert_eq!(merged.task.status, TaskStatus::Done);
        assert_eq!(
            merged.task.delivery_stage, shown,
            "the shown stage never moves back"
        );
        assert!(
            store
                .task_stages(parent.id)
                .await
                .unwrap()
                .iter()
                .any(|s| s.stage == Merged)
        );
        assert!(
            store
                .delivery_in_flight()
                .await
                .unwrap()
                .iter()
                .all(|f| f.task.id != parent.id),
            "at its own last stage it is no longer in flight"
        );
    }
);

store_matrix!(complete_without_stages_ignores_links, |store: Arc<
    dyn Store,
>| async move {
    let fx = Fx::new(store).await;
    let task = fx.claimed("ship", None).await;
    let done = fx
        .store
        .complete_task(&fx.complete_req(task.id, T2, Some(pr(70, PrLinkedBy::CompleteLinks))))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.target, CompletionTarget::Done);
    assert_eq!(done.transitioned.task.status, TaskStatus::Done);
    assert_eq!(done.transitioned.task.delivery_stage, None);
    assert_eq!(fx.store.task_pr(task.id).await.unwrap(), None);
    assert!(fx.store.task_stages(task.id).await.unwrap().is_empty());
    assert!(!fx.kinds(task.id).await.contains(&TaskEventKind::PrLinked));
});

store_matrix!(
    complete_checks_latest_plan,
    |store: Arc<dyn Store>| async move {
        let fx = Fx::new(store).await;
        fx.stages(&[DeliveryStage::InPr]).await;
        let task = fx.claimed("ship", None).await;
        let mut stale = fx.complete_req(task.id, T2, None);
        stale.transition.latest_plan = Some(MessageId::new());
        assert!(fx.store.complete_task(&stale).await.unwrap().is_none());
        assert_eq!(fx.get(task.id).await, task);
    }
);

store_matrix!(
    concurrent_unlinks_record_once,
    |store: Arc<dyn Store>| async move {
        let fx = Fx::new(store).await;
        fx.stages(&[DeliveryStage::InPr, DeliveryStage::Merged])
            .await;
        for round in 0..5 {
            let task = fx.claimed("ship", None).await;
            fx.link(task.id, 80 + round).await;
            let url = pr(80 + round, PrLinkedBy::Agent).url;
            let unlink = || fx.store.unlink_pr(task.id, &url, Actor::Human, None, T2);
            let (a, b) = tokio::join!(unlink(), unlink());
            let removed = [a.unwrap(), b.unwrap()];
            assert_eq!(removed.iter().filter(|r| r.is_some()).count(), 1);
            let unlinked = fx
                .kinds(task.id)
                .await
                .into_iter()
                .filter(|k| *k == TaskEventKind::PrUnlinked)
                .count();
            assert_eq!(unlinked, 1);
        }
    }
);

store_matrix!(stage_change_moves_parent_of_finished_child, |store: Arc<
    dyn Store,
>| async move {
    use DeliveryStage::*;
    let fx = Fx::new(store).await;
    fx.stages(&[InPr, Merged]).await;
    let parent = fx.claimed("parent", None).await;
    let child = fx.claimed("child", Some(parent.id)).await;
    fx.link(child.id, 60).await;
    fx.complete(child.id, T1).await;
    assert_eq!(
        fx.complete(parent.id, T1).await.1,
        CompletionTarget::Delivering(InPr)
    );
    // Still delivering under the new stages: a delivering child holds the parent back.
    assert!(
        settings(&*fx.store, &fx.project, &[InPr, Merged, Released], T2)
            .await
            .is_empty()
    );
    assert_eq!(fx.get(parent.id).await.status, TaskStatus::Delivering);

    // In PR is now the last stage: the child is done, and the parent rule finishes the
    // parent in the same write; both are returned.
    let moved = settings(&*fx.store, &fx.project, &[InPr], T3).await;
    let mut ids: Vec<String> = moved.iter().map(|t| t.id.to_string()).collect();
    ids.sort();
    let mut want = vec![parent.id.to_string(), child.id.to_string()];
    want.sort();
    assert_eq!(ids, want);
    let p = fx.get(parent.id).await;
    assert_eq!(p.status, TaskStatus::Done);
    assert_eq!(p.done_at, Some(T3));
    assert!(moved.contains(&p));
});

store_matrix!(delivering_not_hidden_by_task_list, |store: Arc<
    dyn Store,
>| async move {
    use DeliveryStage::*;
    let fx = Fx::new(store).await;
    fx.stages(&[InPr, Merged]).await;
    let task = fx.claimed("ship", None).await;
    fx.link(task.id, 12).await;
    fx.complete(task.id, T1).await;
    for done in [
        DoneFilter::Any,
        DoneFilter::Unseen { since: T3 },
        DoneFilter::AutoAckedUnseen { since: T0 },
    ] {
        let filter = TaskFilter {
            project: Some(fx.project.id),
            done,
            ..TaskFilter::default()
        };
        let ids: Vec<TaskId> = fx
            .store
            .list_tasks(&filter)
            .await
            .unwrap()
            .iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(ids, [task.id], "{done:?}");
        assert_eq!(fx.store.count_tasks(&filter).await.unwrap(), 1);
    }
});

// ---- stage moves, Mark done and the signal log ----

/// A stage move of `task` to `to` at `at`, by the human, with no signal.
fn stage_move(
    task: TaskId,
    to: DeliveryStage,
    implied: &[DeliveryStage],
    at: time::OffsetDateTime,
) -> StageMove {
    StageMove {
        task,
        to,
        implied: implied.to_vec(),
        signal_id: None,
        detail: None,
        actor: Actor::Human,
        token: None,
        now: at,
        unblock: None,
    }
}

impl Fx {
    async fn advance(
        &self,
        task: TaskId,
        to: DeliveryStage,
        at: time::OffsetDateTime,
    ) -> Option<StageMoved> {
        self.store
            .advance_stage(&stage_move(task, to, &[], at))
            .await
            .unwrap()
    }

    /// A claimed task with PR `#n`, completed into `delivering` at `T1`.
    async fn delivering(&self, title: &str, parent: Option<TaskId>, n: i64) -> Task {
        let task = self.claimed(title, parent).await;
        self.link(task.id, n).await;
        let (task, target) = self.complete(task.id, T1).await;
        assert!(matches!(target, CompletionTarget::Delivering(_)));
        task
    }
}

fn signal(project: axle::domain::ProjectId, delivery_id: Option<&str>) -> DeliverySignal {
    DeliverySignal {
        id: Uuid::now_v7(),
        project_id: project,
        kind: SignalKind::Merged,
        source: SignalSource::Webhook,
        version: None,
        sha: Some("abc123".into()),
        environment: None,
        url: None,
        delivery_id: delivery_id.map(str::to_string),
        outcome: SignalOutcome::Applied,
        matched: 1,
        received_at: T1,
    }
}

store_matrix!(advance_forward_only, |store: Arc<dyn Store>| async move {
    use DeliveryStage::*;
    let fx = Fx::new(store).await;
    fx.stages(&[InPr, Merged, Released]).await;
    let task = fx.claimed("ship", None).await;
    fx.link(task.id, 12).await;
    let before = fx.get(task.id).await;

    let moved = fx.advance(task.id, Merged, T2).await.expect("forward move");
    assert!(!moved.delivered);
    assert_eq!(moved.task.delivery_stage, Some(Merged));
    assert_eq!(moved.task.status, TaskStatus::Claimed);
    assert_eq!(moved.task.version, before.version + 1);
    assert_eq!(moved.task.updated_at, T2);
    assert_eq!(moved.task, fx.get(task.id).await);
    let ev = last_of(
        &fx.store.task_events(task.id).await.unwrap(),
        TaskEventKind::StageReached,
    );
    assert_eq!(
        ev.payload,
        Some(serde_json::json!({ "stage": "merged", "implied": [] }))
    );

    // Back to In PR, or Merged again: nothing changes.
    assert!(fx.advance(task.id, InPr, T3).await.is_none());
    assert!(fx.advance(task.id, Merged, T3).await.is_none());
    assert_eq!(fx.get(task.id).await, moved.task);
    // An unknown task misses the guard too.
    assert!(fx.advance(TaskId::new(), Merged, T3).await.is_none());
});

// axl-b6f193f4: a release that closes a delivering parent (its subtasks done) keeps the
// parent's own stage: the Done row shows Released, not the derived Merged.
store_matrix!(parent_closed_by_release_keeps_its_stage, |store: Arc<
    dyn Store,
>| async move {
    use DeliveryStage::*;
    let fx = Fx::new(store).await;
    fx.stages(&[InPr, Merged, Released]).await;
    let parent = fx.claimed("parent", None).await;
    let child = fx.claimed("review", Some(parent.id)).await;
    fx.link(parent.id, 95).await;
    assert_eq!(fx.complete(child.id, T1).await.1, CompletionTarget::Done);
    assert_eq!(
        fx.complete(parent.id, T1).await.1,
        CompletionTarget::Delivering(InPr)
    );
    let merged = fx.advance(parent.id, Merged, T2).await.expect("merged");
    assert_eq!(merged.task.status, TaskStatus::Delivering);
    assert_eq!(merged.task.delivery_stage, Some(Merged));

    let released = fx.advance(parent.id, Released, T3).await.expect("released");
    assert!(released.delivered);
    assert_eq!(released.task.status, TaskStatus::Done);
    assert_eq!(released.task.delivery_stage, Some(Released));
    assert_eq!(released.task, fx.get(parent.id).await);
});

// The observed Released rows of a parent's direct subtasks, newest first; implied rows,
// other stages, grandchildren and other parents' subtasks are left out.
store_matrix!(subtask_releases_lists_direct_children, |store: Arc<
    dyn Store,
>| async move {
    use DeliveryStage::*;
    let fx = Fx::new(store).await;
    fx.stages(&[InPr, Merged, Released, Deployed]).await;
    let parent = fx.claimed("parent", None).await;
    let other = fx.claimed("other", None).await;
    let a = fx.delivering("a", Some(parent.id), 31).await;
    let b = fx.delivering("b", Some(parent.id), 32).await;
    let c = fx.delivering("c", Some(parent.id), 33).await;
    let grand = fx.delivering("grand", Some(a.id), 34).await;
    let elsewhere = fx.delivering("elsewhere", Some(other.id), 35).await;
    let released = |task, at| {
        let mut m = stage_move(task, Released, &[Merged], at);
        m.detail = Some(serde_json::json!({ "version": "v1" }));
        m
    };
    fx.store
        .advance_stage(&released(a.id, T2))
        .await
        .unwrap()
        .unwrap();
    fx.store
        .advance_stage(&released(b.id, T3))
        .await
        .unwrap()
        .unwrap();
    fx.store
        .advance_stage(&released(grand.id, T3))
        .await
        .unwrap()
        .unwrap();
    fx.store
        .advance_stage(&released(elsewhere.id, T3))
        .await
        .unwrap()
        .unwrap();
    // `c` passes Released on its way to Deployed: implied, not listed.
    fx.store
        .advance_stage(&stage_move(c.id, Deployed, &[Merged, Released], T3))
        .await
        .unwrap()
        .unwrap();

    let rows = fx.store.subtask_releases(&[parent.id]).await.unwrap();
    let got: Vec<(TaskId, TaskId, time::OffsetDateTime)> = rows
        .iter()
        .map(|(p, r)| (*p, r.task_id, r.reached_at))
        .collect();
    assert_eq!(got, [(parent.id, b.id, T3), (parent.id, a.id, T2)]);
    assert!(rows.iter().all(|(_, r)| r.stage == Released && !r.implied));
    assert_eq!(
        rows[0].1.detail,
        Some(serde_json::json!({ "version": "v1" }))
    );
    let both = fx
        .store
        .subtask_releases(&[parent.id, other.id])
        .await
        .unwrap();
    assert_eq!(both.len(), 3);
    assert!(fx.store.subtask_releases(&[]).await.unwrap().is_empty());
});

store_matrix!(
    advance_race_has_one_winner,
    |store: Arc<dyn Store>| async move {
        use DeliveryStage::*;
        let fx = Fx::new(store).await;
        fx.stages(&[InPr, Merged, Released]).await;
        let task = fx.delivering("ship", None, 12).await;
        let (a, b) = (fx.store.clone(), fx.store.clone());
        let (ma, mb) = (
            stage_move(task.id, Merged, &[], T2),
            stage_move(task.id, Merged, &[], T2),
        );
        let (ra, rb) = tokio::join!(a.advance_stage(&ma), b.advance_stage(&mb));
        let winners = [ra.unwrap(), rb.unwrap()]
            .into_iter()
            .filter(Option::is_some)
            .count();
        assert_eq!(winners, 1);
        let reached = fx
            .kinds(task.id)
            .await
            .into_iter()
            .filter(|k| *k == TaskEventKind::StageReached)
            .count();
        assert_eq!(reached, 1);
        let t = fx.get(task.id).await;
        assert_eq!(t.delivery_stage, Some(Merged));
        assert_eq!(t.version, task.version + 1);
    }
);

store_matrix!(
    implied_stages_recorded,
    |store: Arc<dyn Store>| async move {
        use DeliveryStage::*;
        let fx = Fx::new(store).await;
        fx.stages(&[InPr, Merged, Released, Deployed]).await;
        let task = fx.delivering("ship", None, 12).await;
        let signal_id = Uuid::now_v7();
        let detail = serde_json::json!({ "version": "v1.2.0" });
        let m = StageMove {
            signal_id: Some(signal_id),
            detail: Some(detail.clone()),
            ..stage_move(task.id, Released, &[Merged], T2)
        };
        let moved = fx.store.advance_stage(&m).await.unwrap().expect("moves");
        assert_eq!(moved.task.delivery_stage, Some(Released));
        assert_eq!(moved.task.status, TaskStatus::Delivering);

        let rows = fx.store.task_stages(task.id).await.unwrap();
        let stages: Vec<DeliveryStage> = rows.iter().map(|r| r.stage).collect();
        assert_eq!(stages, [InPr, Merged, Released]);
        let merged = &rows[1];
        assert!(merged.implied);
        assert_eq!(merged.reached_at, T2);
        assert_eq!(merged.signal_id, Some(signal_id));
        assert_eq!(merged.detail, None);
        let released = &rows[2];
        assert!(!released.implied);
        assert_eq!(released.reached_at, T2);
        assert_eq!(released.signal_id, Some(signal_id));
        assert_eq!(released.detail, Some(detail));
        let ev = last_of(
            &fx.store.task_events(task.id).await.unwrap(),
            TaskEventKind::StageReached,
        );
        assert_eq!(
            ev.payload,
            Some(serde_json::json!({ "stage": "released", "implied": ["merged"] }))
        );
    }
);

store_matrix_raw!(
    pre_completion_stage_recorded,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        use DeliveryStage::*;
        let fx = Fx::new(store).await;
        fx.stages(&[InPr, Merged]).await;
        let task = fx.claimed("ship", None).await;
        fx.link(task.id, 12).await;
        raw.execute(&format!(
            "UPDATE tasks SET status = 'review' WHERE id = '{}'",
            task.id
        ))
        .await;

        // Merged is the last stage, but a task in review only records it.
        let moved = fx.advance(task.id, Merged, T2).await.expect("moves");
        assert!(!moved.delivered);
        assert_eq!(moved.task.status, TaskStatus::Review);
        assert_eq!(moved.task.delivery_stage, Some(Merged));
        assert_eq!(moved.task.done_at, None);
        let stages: Vec<DeliveryStage> = fx
            .store
            .task_stages(task.id)
            .await
            .unwrap()
            .iter()
            .map(|r| r.stage)
            .collect();
        assert_eq!(stages, [InPr, Merged]);

        // Completing it later goes straight to done.
        let (done, target) = fx.complete(task.id, T3).await;
        assert_eq!(target, CompletionTarget::Done);
        assert_eq!(done.status, TaskStatus::Done);
        assert_eq!(done.done_at, Some(T3));
        assert_eq!(done.delivery_stage, Some(Merged));
    }
);

store_matrix!(last_stage_delivers, |store: Arc<dyn Store>| async move {
    use DeliveryStage::*;
    let fx = Fx::new(store).await;
    fx.stages(&[InPr, Merged]).await;
    let task = fx.delivering("ship", None, 12).await;
    fx.store
        .insert_external_ref(&ExternalRef {
            source: "github".into(),
            host: "github.com".into(),
            external_id: "final-stage-issue".into(),
            task_id: task.id,
            project_id: task.project_id,
            canonical_url: "https://github.com/owner/repo/issues/12".into(),
            metadata_json: r#"{"repository":"owner/repo","number":12}"#.into(),
            created_at: T1,
            updated_at: T1,
        })
        .await
        .unwrap();
    assert_eq!(task.delivery_stage, Some(InPr));

    let moved = fx.advance(task.id, Merged, T2).await.expect("moves");
    assert!(moved.delivered);
    assert_eq!(moved.task.status, TaskStatus::Done);
    assert_eq!(moved.task.done_at, Some(T2));
    assert_eq!(moved.task.delivery_stage, Some(Merged));
    assert_eq!(moved.task, fx.get(task.id).await);
    let kinds = fx.kinds(task.id).await;
    assert_eq!(
        kinds[kinds.len() - 2..],
        [TaskEventKind::StageReached, TaskEventKind::Delivered]
    );
    let ev = last_of(
        &fx.store.task_events(task.id).await.unwrap(),
        TaskEventKind::Delivered,
    );
    assert_eq!(ev.at, T2);
    assert_eq!(ev.payload, Some(serde_json::json!({ "stage": "merged" })));
    let effects = fx
        .store
        .claim_task_source_effects(TaskSourceEffectClaim {
            now: T2,
            lease: time::Duration::minutes(1),
            limit: 10,
        })
        .await
        .unwrap();
    assert_eq!(
        effects
            .iter()
            .filter(|e| e.kind == "comment_completed_close")
            .count(),
        1
    );
    assert!(effects.iter().any(|e| e.effect_key.contains("completed")));

    // A done task never moves again.
    assert!(fx.advance(task.id, Released, T3).await.is_none());
});

store_matrix!(
    project_delivery_completion_enqueues_source_effect,
    |store: Arc<dyn Store>| async move {
        use DeliveryStage::*;
        let fx = Fx::new(store).await;
        fx.stages(&[InPr, Merged]).await;
        let task = fx.delivering("ship from project delivery", None, 14).await;
        fx.store
            .insert_external_ref(&ExternalRef {
                source: "github".into(),
                host: "github.com".into(),
                external_id: "project-delivery-issue".into(),
                task_id: task.id,
                project_id: task.project_id,
                canonical_url: "https://github.com/owner/repo/issues/14".into(),
                metadata_json: r#"{"repository":"owner/repo","number":14}"#.into(),
                created_at: T1,
                updated_at: T1,
            })
            .await
            .unwrap();
        let mut delivery = ProjectDelivery::defaults(&fx.project, T2);
        delivery.stages = vec![InPr];
        let applied = fx
            .store
            .set_project_delivery(&delivery, None, None)
            .await
            .unwrap();
        assert!(applied.finished.iter().any(|f| f.task.id == task.id));
        assert_eq!(fx.get(task.id).await.status, TaskStatus::Done);
        let effects = fx
            .store
            .claim_task_source_effects(TaskSourceEffectClaim {
                now: T2,
                lease: time::Duration::minutes(1),
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(
            effects
                .iter()
                .filter(|e| e.kind == "comment_completed_close")
                .count(),
            1
        );
    }
);

store_matrix!(
    done_at_only_at_final_stage,
    |store: Arc<dyn Store>| async move {
        use DeliveryStage::*;
        let fx = Fx::new(store).await;
        fx.stages(&[InPr, Merged, Released]).await;
        let task = fx.delivering("ship", None, 12).await;
        assert_eq!(task.status, TaskStatus::Delivering);
        assert_eq!(task.done_at, None);

        let moved = fx.advance(task.id, Merged, T2).await.expect("moves");
        assert!(!moved.delivered);
        assert_eq!(moved.task.status, TaskStatus::Delivering);
        assert_eq!(moved.task.done_at, None);

        // A later signal skipping past the last stage finishes it too.
        let moved = fx.advance(task.id, Deployed, T3).await.expect("moves");
        assert!(moved.delivered);
        assert_eq!(moved.task.status, TaskStatus::Done);
        assert_eq!(moved.task.done_at, Some(T3));
    }
);

store_matrix!(
    advance_parent_keeps_minimum,
    |store: Arc<dyn Store>| async move {
        use DeliveryStage::*;
        let fx = Fx::new(store).await;
        fx.stages(&[InPr, Merged, Released]).await;
        let parent = fx.claimed("parent", None).await;
        // The child first: a subtask asked for under a running task with its own PR goes
        // beside it, under a new parent.
        let child = fx.claimed("child", Some(parent.id)).await;
        fx.link(parent.id, 70).await;
        fx.link(child.id, 71).await;
        let (child, target) = fx.complete(child.id, T1).await;
        assert!(matches!(target, CompletionTarget::Delivering(_)));
        let (p, target) = fx.complete(parent.id, T1).await;
        assert_eq!(target, CompletionTarget::Delivering(InPr));
        assert_eq!(p.delivery_stage, Some(InPr));

        // The parent's own PR reaches Released: its shown stage stays the child's In PR.
        let moved = fx.advance(parent.id, Released, T2).await.expect("moves");
        assert!(!moved.delivered);
        assert_eq!(moved.task.status, TaskStatus::Delivering);
        assert_eq!(moved.task.delivery_stage, Some(InPr));
        // Its own stage is Released, so Released again misses.
        assert!(fx.advance(parent.id, Released, T2).await.is_none());

        // The child moving pulls the parent forward to the new minimum.
        fx.advance(child.id, Merged, T2).await.expect("moves");
        let p = fx.get(parent.id).await;
        assert_eq!(p.status, TaskStatus::Delivering);
        assert_eq!(p.delivery_stage, Some(Merged));

        // The child finishing finishes the parent (its own PR is past the last stage).
        let moved = fx.advance(child.id, Released, T3).await.expect("moves");
        assert!(moved.delivered);
        let p = fx.get(parent.id).await;
        assert_eq!(p.status, TaskStatus::Done);
        assert_eq!(p.done_at, Some(T3));
    }
);

store_matrix!(mark_delivered_guarded, |store: Arc<dyn Store>| async move {
    use DeliveryStage::*;
    let fx = Fx::new(store).await;
    fx.stages(&[InPr, Merged, Released]).await;
    let claimed = fx.claimed("not yet", None).await;
    assert!(
        fx.store
            .mark_delivered(claimed.id, Actor::Human, None, T2, None)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(fx.get(claimed.id).await, claimed);

    let parent = fx.claimed("parent", None).await;
    let task = fx.delivering("ship", Some(parent.id), 12).await;
    let done = fx
        .store
        .mark_delivered(task.id, Actor::Human, None, T2, None)
        .await
        .unwrap()
        .expect("delivering task")
        .task;
    assert_eq!(done.status, TaskStatus::Done);
    assert_eq!(done.done_at, Some(T2));
    assert_eq!(done.updated_at, T2);
    assert_eq!(done.version, task.version + 1);
    assert_eq!(done.delivery_stage, Some(InPr));
    assert_eq!(done, fx.get(task.id).await);
    let ev = last_of(
        &fx.store.task_events(task.id).await.unwrap(),
        TaskEventKind::Delivered,
    );
    assert_eq!(ev.note.as_deref(), Some("marked done by the human"));
    assert_eq!(ev.actor, Actor::Human);

    // The parent rule ran: the last open child closed.
    let kinds = fx.kinds(parent.id).await;
    assert!(kinds.contains(&TaskEventKind::ChildDone), "{kinds:?}");
    assert!(
        kinds.contains(&TaskEventKind::ChildrenComplete),
        "{kinds:?}"
    );
    assert_eq!(fx.get(parent.id).await.status, TaskStatus::Review);

    // Done already: nothing more.
    assert!(
        fx.store
            .mark_delivered(task.id, Actor::Human, None, T3, None)
            .await
            .unwrap()
            .is_none()
    );
});

store_matrix!(signal_dedupe, |store: Arc<dyn Store>| async move {
    let project = store.upsert_project(PROJECT, "axle", T0).await.unwrap();
    let other = store
        .upsert_project("github.com/reyemtech/other", "other", T0)
        .await
        .unwrap();
    assert_eq!(
        store
            .insert_signal(&signal(project.id, Some("d-1")))
            .await
            .unwrap(),
        SignalInsert::Inserted
    );
    assert_eq!(
        store
            .insert_signal(&signal(project.id, Some("d-1")))
            .await
            .unwrap(),
        SignalInsert::Duplicate
    );
    // Another project's delivery ids are its own.
    assert_eq!(
        store
            .insert_signal(&signal(other.id, Some("d-1")))
            .await
            .unwrap(),
        SignalInsert::Inserted
    );
    // Signals without a delivery id never collide.
    for _ in 0..2 {
        assert_eq!(
            store
                .insert_signal(&signal(project.id, None))
                .await
                .unwrap(),
            SignalInsert::Inserted
        );
    }
});

// ---- DeliveryService ----

/// `Fx` plus a `DeliveryService` over the same store (its clock reads `T1`).
struct Dx {
    fx: Fx,
    svc: DeliveryService,
}

fn pr_url(n: i64) -> String {
    format!("https://github.com/reyemtech/axle/pull/{n}")
}

impl Dx {
    async fn new(store: Arc<dyn Store>) -> Self {
        let svc = DeliveryService::new(store.clone(), Arc::new(TestClock::new(T1)));
        Dx {
            fx: Fx::new(store).await,
            svc,
        }
    }

    async fn agent(&self, host: &str) -> Resolved {
        IdentityService::resolve(
            &*self.fx.store,
            &TestClock::new(T0),
            IdentityInput {
                project_key: Some(PROJECT.into()),
                host: host.into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: common::token(&*self.fx.store).await,
                folder: None,
            },
        )
        .await
        .unwrap()
    }

    async fn stages(&self, stages: &[DeliveryStage]) {
        self.svc
            .set_stages(&self.fx.project, stages.to_vec())
            .await
            .unwrap();
    }

    /// The owner completes a claimed task whose `links` hold PR `n`.
    async fn delivering(&self, title: &str, n: i64) -> Task {
        let task = self.fx.claimed(title, None).await;
        self.fx
            .svc
            .complete(
                &self.fx.owner,
                task.id,
                Completion {
                    summary: "shipped".into(),
                    links: vec![pr_url(n)],
                    ..Completion::default()
                },
            )
            .await
            .unwrap()
    }
}

store_matrix!(agent_link_permissions, |store: Arc<dyn Store>| async move {
    let dx = Dx::new(store).await;
    let other = dx.agent("other-host").await;
    let stranger = dx.agent("stranger-host").await;
    // Created by the owner agent, then released and claimed by `other`.
    let task = dx.fx.claimed("work", None).await;
    dx.fx.svc.force_release(task.id).await.unwrap();
    dx.fx.svc.claim(&other, task.id).await.unwrap();

    // A third agent may not report it; the creator and the owner may.
    let err = dx
        .svc
        .link_pr(Caller::Agent(&stranger), task.id, &pr_url(7))
        .await
        .unwrap_err();
    assert!(matches!(err, DeliveryError::NotAllowed), "{err}");
    assert_eq!(
        err.to_string(),
        "only the task's owner or creator can report its PR"
    );
    let linked = dx
        .svc
        .link_pr(Caller::Agent(&dx.fx.owner), task.id, &pr_url(7))
        .await
        .unwrap();
    assert_eq!(linked.delivery_stage, Some(DeliveryStage::InPr));
    dx.svc
        .link_pr(Caller::Agent(&other), task.id, &pr_url(8))
        .await
        .unwrap();
    let pr = dx.fx.store.task_pr(task.id).await.unwrap().unwrap();
    assert_eq!(pr.number, Some(8));
    assert_eq!(pr.linked_by, PrLinkedBy::Agent);

    // The human may link any task.
    let human = dx.fx.claimed("other work", None).await;
    dx.svc
        .link_pr(Caller::Human, human.id, &pr_url(9))
        .await
        .unwrap();
    assert_eq!(
        dx.fx
            .store
            .task_pr(human.id)
            .await
            .unwrap()
            .unwrap()
            .linked_by,
        PrLinkedBy::Human
    );

    // A cancelled task is closed.
    let dropped = dx.fx.claimed("dropped", None).await;
    dx.fx.svc.cancel(Caller::Human, dropped.id).await.unwrap();
    let err = dx
        .svc
        .link_pr(Caller::Agent(&dx.fx.owner), dropped.id, &pr_url(10))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            DeliveryError::Task(TaskError::Closed(TaskStatus::Cancelled))
        ),
        "{err}"
    );
});

store_matrix_raw!(
    link_error_messages,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let dx = Dx::new(store).await;
        let me = Caller::Agent(&dx.fx.owner);
        let first = dx.fx.claimed("first", None).await;
        let second = dx.fx.claimed("second", None).await;

        let err = dx
            .svc
            .link_pr(me, first.id, "https://github.com/reyemtech/axle/issues/1")
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "pr must be a pull request in github.com/reyemtech/axle"
        );
        let err = dx
            .svc
            .link_pr(me, first.id, "https://github.com/other/repo/pull/1")
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "github.com/other/repo isn't an Axle project yet: register it (Projects in the UI, \
             or the GitHub App sync), then link again"
        );

        dx.svc.link_pr(me, first.id, &pr_url(7)).await.unwrap();
        let err = dx.svc.link_pr(me, second.id, &pr_url(7)).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("PR #7 is already linked to task {}", first.id)
        );

        set_stage(&raw, first.id, DeliveryStage::Merged).await;
        let err = dx.svc.link_pr(me, first.id, &pr_url(8)).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "this task was already merged via #7; open a new task for follow-up work"
        );

        assert_eq!(
            DeliveryError::Delivering.to_string(),
            "this task is delivering; use Mark done or Force release"
        );
        assert_eq!(
            DeliveryError::NoNextStage.to_string(),
            "this task is already at its last delivery stage"
        );
        assert_eq!(
            DeliveryError::NotDelivering.to_string(),
            "this task is not delivering"
        );
        assert_eq!(
            DeliveryError::TakenBy {
                number: None,
                task: first.id
            }
            .to_string(),
            format!("this PR is already linked to task {}", first.id)
        );
    }
);

store_matrix_raw!(
    advance_moves_one_column,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let dx = Dx::new(store).await;
        dx.stages(&[DeliveryStage::Deployed, DeliveryStage::InPr])
            .await;
        let task = dx.delivering("ship", 7).await;
        assert_eq!(task.status, TaskStatus::Delivering);
        assert_eq!(task.delivery_stage, Some(DeliveryStage::InPr));

        let done = dx.svc.advance(task.id).await.unwrap();
        assert_eq!(done.status, TaskStatus::Done);
        assert_eq!(done.delivery_stage, Some(DeliveryStage::Deployed));
        assert_eq!(done.done_at, Some(T1));
        let stages = dx.fx.store.task_stages(task.id).await.unwrap();
        let reached: Vec<_> = stages.iter().map(|s| (s.stage, s.implied)).collect();
        assert_eq!(
            reached,
            vec![
                (DeliveryStage::InPr, false),
                (DeliveryStage::Merged, true),
                (DeliveryStage::Released, true),
                (DeliveryStage::Deployed, false),
            ]
        );
        assert_eq!(
            raw.count(
                "SELECT COUNT(*) FROM delivery_signals
                 WHERE source = 'human' AND kind = 'deployed' AND outcome = 'applied'
                   AND matched = 1"
            )
            .await,
            1
        );
        assert!(
            dx.fx
                .kinds(task.id)
                .await
                .contains(&TaskEventKind::Delivered)
        );

        // A done task is not delivering.
        let err = dx.svc.advance(task.id).await.unwrap_err();
        assert!(matches!(err, DeliveryError::NotDelivering), "{err}");
        let err = dx.svc.mark_done(task.id).await.unwrap_err();
        assert!(matches!(err, DeliveryError::NotDelivering), "{err}");
    }
);

store_matrix_raw!(
    advance_at_waiting_goes_to_first,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let dx = Dx::new(store).await;
        dx.stages(&[DeliveryStage::Released]).await;
        let task = dx.delivering("ship", 7).await;
        assert_eq!(task.status, TaskStatus::Delivering);
        let view = dx.svc.view(&task).await.unwrap().expect("has stages");
        assert_eq!(view.column, Some((DeliveryStage::Released, true)));
        assert_eq!(view.pr.map(|p| p.number), Some(Some(7)));

        let done = dx.svc.advance(task.id).await.unwrap();
        assert_eq!(done.status, TaskStatus::Done);
        let stages = dx.fx.store.task_stages(task.id).await.unwrap();
        let merged = stages.iter().find(|s| s.stage == DeliveryStage::Merged);
        assert!(merged.is_some_and(|s| s.implied));
        assert_eq!(
            raw.count("SELECT COUNT(*) FROM delivery_signals WHERE kind = 'released'")
                .await,
            1
        );
    }
);

store_matrix_raw!(
    no_next_stage_and_mark_done,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let dx = Dx::new(store).await;
        dx.stages(&[DeliveryStage::InPr, DeliveryStage::Merged])
            .await;
        // A delivering task already past every enabled stage has nowhere to advance to.
        let stuck = dx.delivering("stuck", 7).await;
        set_stage(&raw, stuck.id, DeliveryStage::Deployed).await;
        let err = dx.svc.advance(stuck.id).await.unwrap_err();
        assert!(matches!(err, DeliveryError::NoNextStage), "{err}");

        // The human may mark it done, skipping the stages.
        let done = dx.svc.mark_done(stuck.id).await.unwrap();
        assert_eq!(done.status, TaskStatus::Done);
        assert_eq!(done.done_at, Some(T1));

        // An open task is not delivering.
        let open = dx.fx.claimed("open", None).await;
        let err = dx.svc.mark_done(open.id).await.unwrap_err();
        assert!(matches!(err, DeliveryError::NotDelivering), "{err}");
    }
);

store_matrix!(force_release_keeps_pr, |store: Arc<dyn Store>| async move {
    let dx = Dx::new(store).await;
    dx.stages(&[DeliveryStage::InPr, DeliveryStage::Merged])
        .await;
    let task = dx.delivering("ship", 7).await;
    assert_eq!(task.status, TaskStatus::Delivering);

    // The PR cannot be unlinked while delivering.
    let err = dx
        .svc
        .unlink_pr(task.id, None, Actor::Human, None)
        .await
        .unwrap_err();
    assert!(matches!(err, DeliveryError::Delivering), "{err}");

    let released = dx.fx.svc.force_release(task.id).await.unwrap();
    assert_eq!(released.status, TaskStatus::Open);
    assert_eq!(released.delivery_stage, Some(DeliveryStage::InPr));
    assert!(dx.fx.store.task_pr(task.id).await.unwrap().is_some());

    // A delivering task may also be cancelled.
    let other = dx.delivering("other", 9).await;
    assert_eq!(other.status, TaskStatus::Delivering);
    let cancelled = dx.fx.svc.cancel(Caller::Human, other.id).await.unwrap();
    assert_eq!(cancelled.status, TaskStatus::Cancelled);
});

store_matrix!(complete_reads_links, |store: Arc<dyn Store>| async move {
    let dx = Dx::new(store).await;
    dx.stages(&[DeliveryStage::InPr, DeliveryStage::Merged])
        .await;
    let task = dx.fx.claimed("ship", None).await;
    let done = dx
        .fx
        .svc
        .complete(
            &dx.fx.owner,
            task.id,
            Completion {
                summary: "shipped".into(),
                // Only the third is a PR of this project's repo.
                links: vec![
                    "https://example.com/notes".into(),
                    "https://github.com/other/repo/pull/1".into(),
                    "https://github.com/reyemtech/axle/pull/7".into(),
                ],
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(done.status, TaskStatus::Delivering);
    assert_eq!(done.done_at, None);
    let pr = dx.fx.store.task_pr(task.id).await.unwrap().unwrap();
    assert_eq!(pr.number, Some(7));
    assert_eq!(pr.linked_by, PrLinkedBy::CompleteLinks);

    // Without stages a completion is a plain done, as before.
    let plain = dx.fx.claimed("plain", None).await;
    dx.stages(&[]).await;
    let done = dx
        .fx
        .svc
        .complete(&dx.fx.owner, plain.id, Completion::default())
        .await
        .unwrap();
    assert_eq!(done.status, TaskStatus::Done);
});

store_matrix!(
    set_stages_unknown_project,
    |store: Arc<dyn Store>| async move {
        let svc = DeliveryService::new(store, Arc::new(TestClock::new(T1)));
        let ghost = Project {
            id: axle::domain::ProjectId::new(),
            key: "github.com/ghost/none".into(),
            display_name: "ghost".into(),
            created_at: T0,
            local_host: None,
            adopt_key: None,
            source: axle::domain::ProjectSource::AgentCheckout,
            hidden_at: None,
            app_visible: None,
        };
        let err = svc
            .set_stages(&ghost, vec![DeliveryStage::InPr])
            .await
            .unwrap_err();
        assert!(
            matches!(err, DeliveryError::Store(StoreError::NotFound("project"))),
            "{err}"
        );
    }
);

store_matrix!(child_through_delivery_notifies_parent, |store: Arc<
    dyn Store,
>| async move {
    let dx = Dx::new(store).await;
    dx.stages(&[DeliveryStage::InPr, DeliveryStage::Merged])
        .await;
    let parent = dx.fx.claimed("parent", None).await;
    let child = dx.fx.claimed("child", Some(parent.id)).await;
    dx.fx
        .svc
        .complete(
            &dx.fx.owner,
            child.id,
            Completion {
                summary: "shipped".into(),
                links: vec![pr_url(7)],
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    // Finishing through delivery tells the parent's thread, as a plain done does.
    dx.svc.advance(child.id).await.unwrap();
    let subjects: Vec<_> = dx
        .fx
        .store
        .task_thread(parent.id)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|m| m.subject)
        .collect();
    assert!(
        subjects.contains(&"child task delivering".to_string()),
        "{subjects:?}"
    );
    assert!(
        subjects.contains(&"child task done".to_string()),
        "{subjects:?}"
    );
});

/// The last open child of a claimed parent finishing through delivery closes the parent's
/// children like a plain done: the high-importance message, and the parent's move to review
/// published.
async fn last_child_through_delivery(store: Arc<dyn Store>, mark_done: bool) {
    let clock = Arc::new(TestClock::new(T1));
    let bus = axle::events::EventBus::new(store.clone(), clock.clone());
    let mut rx = bus.subscribe();
    let svc = DeliveryService::new(store.clone(), clock).with_events(bus);
    let dx = Dx {
        fx: Fx::new(store).await,
        svc,
    };
    dx.stages(&[DeliveryStage::InPr, DeliveryStage::Merged])
        .await;
    let parent = dx.fx.claimed("parent", None).await;
    let child = dx.fx.claimed("child", Some(parent.id)).await;
    dx.fx
        .svc
        .complete(
            &dx.fx.owner,
            child.id,
            Completion {
                summary: "shipped".into(),
                links: vec![pr_url(7)],
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(dx.fx.get(parent.id).await.status, TaskStatus::Claimed);
    while rx.try_recv().is_ok() {}

    if mark_done {
        dx.svc.mark_done(child.id).await.unwrap();
    } else {
        dx.svc.advance(child.id).await.unwrap();
    }
    assert_eq!(dx.fx.get(parent.id).await.status, TaskStatus::Review);
    let subjects: Vec<_> = dx
        .fx
        .store
        .task_thread(parent.id)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|m| m.subject)
        .collect();
    assert!(
        subjects.contains(&"child tasks complete".to_string()),
        "{subjects:?}"
    );
    let mut parent_changes = Vec::new();
    while let Ok(e) = rx.try_recv() {
        if let axle::events::Event::TaskChanged {
            id, status, kind, ..
        } = e
            && id == parent.id
        {
            parent_changes.push((status, kind));
        }
    }
    assert_eq!(
        parent_changes,
        vec![(TaskStatus::Review, TaskEventKind::ChildrenComplete)]
    );
}

store_matrix!(last_child_advanced_closes_parent_children, |store: Arc<
    dyn Store,
>| async move {
    last_child_through_delivery(store, false).await
});

store_matrix!(
    last_child_marked_done_closes_parent_children,
    |store: Arc<dyn Store>| async move { last_child_through_delivery(store, true).await }
);

/// Delivery finishing a leaf can finish its `delivering` parent and close the grandparent's
/// last open child: the grandparent's coordinator is told both, and its move is published.
/// How the leaf is finished in `cascade_notifies_grandparent`.
#[derive(Clone, Copy)]
enum LeafFinish {
    MarkDone,
    Advance,
    /// The project's stages are turned off, which finishes every delivering task.
    StagesOff,
}

async fn cascade_notifies_grandparent(store: Arc<dyn Store>, how: LeafFinish) {
    let clock = Arc::new(TestClock::new(T1));
    let bus = axle::events::EventBus::new(store.clone(), clock.clone());
    let mut rx = bus.subscribe();
    let svc = DeliveryService::new(store.clone(), clock).with_events(bus);
    let dx = Dx {
        fx: Fx::new(store).await,
        svc,
    };
    dx.stages(&[DeliveryStage::InPr, DeliveryStage::Merged])
        .await;
    let grandparent = dx.fx.claimed("grandparent", None).await;
    let parent = dx.fx.claimed("parent", Some(grandparent.id)).await;
    let leaf = dx.fx.delivering("leaf", Some(parent.id), 7).await;
    let (parent, target) = dx.fx.complete(parent.id, T1).await;
    assert!(matches!(target, CompletionTarget::Delivering(_)));
    assert_eq!(parent.status, TaskStatus::Delivering);
    while rx.try_recv().is_ok() {}

    match how {
        LeafFinish::MarkDone => {
            dx.svc.mark_done(leaf.id).await.unwrap();
        }
        LeafFinish::Advance => {
            dx.svc.advance(leaf.id).await.unwrap();
        }
        LeafFinish::StagesOff => dx.stages(&[]).await,
    }
    assert_eq!(dx.fx.get(leaf.id).await.status, TaskStatus::Done);
    assert_eq!(dx.fx.get(parent.id).await.status, TaskStatus::Done);
    assert_eq!(dx.fx.get(grandparent.id).await.status, TaskStatus::Review);
    let subjects: Vec<_> = dx
        .fx
        .store
        .task_thread(grandparent.id)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|m| m.subject)
        .collect();
    assert!(
        subjects.contains(&"child task done".to_string()),
        "{subjects:?}"
    );
    assert!(
        subjects.contains(&"child tasks complete".to_string()),
        "{subjects:?}"
    );
    let mut changes = Vec::new();
    while let Ok(e) = rx.try_recv() {
        if let axle::events::Event::TaskChanged {
            id, status, kind, ..
        } = e
            && (id == parent.id || id == grandparent.id)
        {
            changes.push((id, status, kind));
        }
    }
    assert!(
        changes.contains(&(parent.id, TaskStatus::Done, TaskEventKind::Delivered)),
        "{changes:?}"
    );
    assert!(
        changes.contains(&(
            grandparent.id,
            TaskStatus::Review,
            TaskEventKind::ChildrenComplete
        )),
        "{changes:?}"
    );
}

store_matrix!(cascade_mark_done_notifies_grandparent, |store: Arc<
    dyn Store,
>| async move {
    cascade_notifies_grandparent(store, LeafFinish::MarkDone).await
});

store_matrix!(cascade_advance_notifies_grandparent, |store: Arc<
    dyn Store,
>| async move {
    cascade_notifies_grandparent(store, LeafFinish::Advance).await
});

store_matrix!(cascade_stages_off_notifies_grandparent, |store: Arc<
    dyn Store,
>| async move {
    cascade_notifies_grandparent(store, LeafFinish::StagesOff).await
});

// One stage save that finishes two delivering siblings moves their delivering parent once:
// its claimed parent hears "child task done" once, and the parent's move is published once.
store_matrix!(
    stage_save_finishing_siblings_announces_their_parent_once,
    |store: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(T1));
        let bus = axle::events::EventBus::new(store.clone(), clock.clone());
        let mut rx = bus.subscribe();
        let svc = DeliveryService::new(store.clone(), clock).with_events(bus);
        let dx = Dx {
            fx: Fx::new(store).await,
            svc,
        };
        dx.stages(&[DeliveryStage::InPr, DeliveryStage::Merged])
            .await;
        let grandparent = dx.fx.claimed("grandparent", None).await;
        let parent = dx.fx.claimed("parent", Some(grandparent.id)).await;
        let a = dx.fx.delivering("a", Some(parent.id), 7).await;
        let b = dx.fx.delivering("b", Some(parent.id), 8).await;
        let (parent, _) = dx.fx.complete(parent.id, T1).await;
        assert_eq!(parent.status, TaskStatus::Delivering);
        while rx.try_recv().is_ok() {}

        // Turning stages off finishes both siblings in one transaction (one `updated_at`).
        dx.stages(&[]).await;
        for id in [a.id, b.id, parent.id] {
            assert_eq!(dx.fx.get(id).await.status, TaskStatus::Done);
        }
        let about_parent = dx
            .fx
            .store
            .task_thread(grandparent.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|m| {
                m.subject.as_deref() == Some("child task done") && m.body.contains("\"parent\"")
            })
            .count();
        assert_eq!(about_parent, 1);
        let mut parent_moves = 0;
        while let Ok(e) = rx.try_recv() {
            if let axle::events::Event::TaskChanged { id, kind, .. } = e
                && id == parent.id
                && kind == TaskEventKind::Delivered
            {
                parent_moves += 1;
            }
        }
        assert_eq!(parent_moves, 1);
    }
);

// A parent delivering only through its child stays delivering when that child is
// force-released and the project's stages are saved again: it still has an open child.
store_matrix!(
    stages_save_keeps_parent_with_reopened_child,
    |store: Arc<dyn Store>| async move {
        let dx = Dx::new(store).await;
        let stages = [DeliveryStage::InPr, DeliveryStage::Merged];
        dx.stages(&stages).await;
        let parent = dx.fx.claimed("parent", None).await;
        let child = dx.fx.delivering("child", Some(parent.id), 7).await;
        let (parent, _) = dx.fx.complete(parent.id, T1).await;
        assert_eq!(parent.status, TaskStatus::Delivering);
        dx.fx.svc.force_release(child.id).await.unwrap();
        assert_eq!(dx.fx.get(child.id).await.status, TaskStatus::Open);

        let moved = dx
            .svc
            .set_stages(&dx.fx.project, stages.to_vec())
            .await
            .unwrap();
        assert!(moved.is_empty(), "{moved:?}");
        assert_eq!(dx.fx.get(parent.id).await.status, TaskStatus::Delivering);
        // Turning delivery off does not finish it either while the child is open.
        dx.stages(&[]).await;
        assert_eq!(dx.fx.get(parent.id).await.status, TaskStatus::Delivering);
    }
);

// ---- a task delivery finishes unblocks the tasks waiting on it ----

/// How the waited-on task is finished in `unblock_through_delivery`.
#[derive(Clone, Copy)]
enum Finish {
    MarkDone,
    LastStage,
    StagesOff,
    /// The target is a `delivering` parent; its last child's **Mark done** finishes it.
    ParentClosed,
}

/// A task blocked on a delivering task is unblocked when delivery makes that task `done`,
/// exactly as after a plain `done`: the `unblocked` event, the thread note and a published
/// `TaskChanged(Unblocked)`.
async fn unblock_through_delivery(store: Arc<dyn Store>, how: Finish) {
    let clock = Arc::new(TestClock::new(T1));
    let bus = axle::events::EventBus::new(store.clone(), clock.clone());
    let mut rx = bus.subscribe();
    let svc = DeliveryService::new(store.clone(), clock).with_events(bus);
    let dx = Dx {
        fx: Fx::new(store).await,
        svc,
    };
    dx.stages(&[DeliveryStage::InPr, DeliveryStage::Merged])
        .await;
    let (target, child) = match how {
        Finish::ParentClosed => {
            let parent = dx.fx.claimed("parent", None).await;
            let child = dx.fx.delivering("child", Some(parent.id), 7).await;
            let (parent, target) = dx.fx.complete(parent.id, T1).await;
            assert!(matches!(target, CompletionTarget::Delivering(_)));
            (parent, Some(child))
        }
        _ => (dx.delivering("target", 7).await, None),
    };
    assert_eq!(target.status, TaskStatus::Delivering);
    let waiter = dx.fx.claimed("waiter", None).await;
    dx.fx
        .svc
        .block_with(
            &dx.fx.owner,
            waiter.id,
            axle::service::tasks::BlockInput {
                ask: None,
                options: None,
                reason: Some("needs the target".into()),
                waiting_on: Some(WaitingOn::Task(target.id)),
                unblock: None,
                until: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(dx.fx.get(waiter.id).await.status, TaskStatus::Blocked);
    while rx.try_recv().is_ok() {}

    match how {
        Finish::MarkDone => drop(dx.svc.mark_done(target.id).await.unwrap()),
        Finish::LastStage => drop(dx.svc.advance(target.id).await.unwrap()),
        Finish::StagesOff => dx.stages(&[]).await,
        Finish::ParentClosed => drop(dx.svc.mark_done(child.unwrap().id).await.unwrap()),
    }
    assert_eq!(dx.fx.get(target.id).await.status, TaskStatus::Done);
    let after = dx.fx.get(waiter.id).await;
    assert!(
        matches!(after.status, TaskStatus::Claimed | TaskStatus::Open),
        "{:?}",
        after.status
    );
    assert!(after.block.is_none());
    let events = dx.fx.store.task_events(waiter.id).await.unwrap();
    let unblocked = last_of(&events, TaskEventKind::Unblocked);
    assert_eq!(
        unblocked.payload.unwrap()["waiting_task_id"],
        target.id.to_string()
    );
    let thread = dx.fx.store.task_thread(waiter.id).await.unwrap();
    assert!(
        thread
            .iter()
            .any(|m| m.body.starts_with("unblocked: \"") && m.body.contains("is done")),
        "{thread:?}"
    );
    let mut published = Vec::new();
    while let Ok(e) = rx.try_recv() {
        if let axle::events::Event::TaskChanged { id, kind, .. } = e
            && id == waiter.id
        {
            published.push(kind);
        }
    }
    assert!(
        published.contains(&TaskEventKind::Unblocked),
        "{published:?}"
    );
}

store_matrix!(
    mark_done_unblocks_waiting,
    |store: Arc<dyn Store>| async move { unblock_through_delivery(store, Finish::MarkDone).await }
);

store_matrix!(
    last_stage_unblocks_waiting,
    |store: Arc<dyn Store>| async move { unblock_through_delivery(store, Finish::LastStage).await }
);

store_matrix!(
    stages_off_unblocks_waiting,
    |store: Arc<dyn Store>| async move { unblock_through_delivery(store, Finish::StagesOff).await }
);

store_matrix!(delivering_parent_closing_unblocks_waiting, |store: Arc<
    dyn Store,
>| async move {
    unblock_through_delivery(store, Finish::ParentClosed).await
});

store_matrix!(advance_parent_follows_its_own_stage, |store: Arc<
    dyn Store,
>| async move {
    use DeliveryStage::*;
    let dx = Dx::new(store).await;
    dx.stages(&[InPr, Merged, Released]).await;
    let parent = dx.fx.claimed("parent", None).await;
    let child = dx.fx.claimed("child", Some(parent.id)).await;
    let complete = |id: TaskId, n: i64| {
        let dx = &dx;
        async move {
            dx.fx
                .svc
                .complete(
                    &dx.fx.owner,
                    id,
                    Completion {
                        summary: "shipped".into(),
                        links: vec![pr_url(n)],
                        ..Completion::default()
                    },
                )
                .await
                .unwrap()
        }
    };
    complete(child.id, 51).await;
    let p = complete(parent.id, 50).await;
    assert_eq!(p.status, TaskStatus::Delivering);

    // The parent's own PR merges; the slower child holds its shown stage at In PR.
    let p = dx.svc.advance(parent.id).await.unwrap();
    assert_eq!(p.delivery_stage, Some(InPr));
    // The next advance goes on from the parent's own Merged, to Released.
    let p = dx.svc.advance(parent.id).await.unwrap();
    assert_eq!(p.status, TaskStatus::Delivering);
    let own: Vec<_> = dx
        .fx
        .store
        .task_stages(parent.id)
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.stage)
        .collect();
    assert_eq!(own, vec![InPr, Merged, Released]);
    let err = dx.svc.advance(parent.id).await.unwrap_err();
    assert!(matches!(err, DeliveryError::NoNextStage), "{err}");
});

/// The parent's own `task_stages`, as `(stage, implied)`.
async fn own_rows(dx: &Dx, task: TaskId) -> Vec<(DeliveryStage, bool)> {
    dx.fx
        .store
        .task_stages(task)
        .await
        .unwrap()
        .into_iter()
        .map(|s| (s.stage, s.implied))
        .collect()
}

store_matrix_raw!(
    advance_linked_parent_from_its_own_stage,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        use DeliveryStage::*;
        let dx = Dx::new(store).await;
        dx.stages(&[InPr, Merged, Released]).await;
        let parent = dx.fx.claimed("parent", None).await;
        let child = dx.fx.claimed("child", Some(parent.id)).await;
        dx.fx.link(child.id, 80).await;
        set_stage(&raw, child.id, Merged).await;
        dx.fx.complete(child.id, T1).await;
        dx.fx.complete(parent.id, T1).await;
        // Shown at the child's Merged; its own PR, linked now, is only In PR.
        dx.fx.link(parent.id, 81).await;
        assert_eq!(dx.fx.get(parent.id).await.delivery_stage, Some(Merged));
        assert_eq!(own_rows(&dx, parent.id).await, vec![(InPr, false)]);

        // Advance goes from its own In PR to Merged, not from the shown Merged to Released.
        let p = dx.svc.advance(parent.id).await.unwrap();
        assert_eq!(p.status, TaskStatus::Delivering);
        assert_eq!(
            own_rows(&dx, parent.id).await,
            vec![(InPr, false), (Merged, false)]
        );
    }
);

store_matrix_raw!(
    advance_linked_parent_past_inherited_last_stage,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        use DeliveryStage::*;
        let dx = Dx::new(store).await;
        dx.stages(&[InPr, Merged]).await;
        let other = dx
            .fx
            .store
            .upsert_project("github.com/reyemtech/other", "other", T0)
            .await
            .unwrap();
        settings(&*dx.fx.store, &other, &DeliveryStage::ALL, T0).await;
        let parent = dx.fx.claimed("parent", None).await;
        let child = dx.fx.claimed("child", Some(parent.id)).await;
        dx.fx.link(child.id, 82).await;
        // The child lives in the other project, which delivers past Merged.
        raw.execute(&format!(
            "UPDATE tasks SET project_id = '{}' WHERE id = '{}'",
            other.id, child.id
        ))
        .await;
        set_stage(&raw, child.id, Merged).await;
        dx.fx.complete(child.id, T1).await;
        dx.fx.complete(parent.id, T1).await;
        dx.fx.link(parent.id, 83).await;
        // Shown at Merged, the parent project's last stage; its own PR is only In PR.
        let p = dx.fx.get(parent.id).await;
        assert_eq!(p.status, TaskStatus::Delivering);
        assert_eq!(p.delivery_stage, Some(Merged));

        // Its own PR still has Merged ahead: not NoNextStage.
        let p = dx.svc.advance(parent.id).await.unwrap();
        // The delivering child still holds it.
        assert_eq!(p.status, TaskStatus::Delivering);
        assert_eq!(
            own_rows(&dx, parent.id).await,
            vec![(InPr, false), (Merged, false)]
        );
        let err = dx.svc.advance(parent.id).await.unwrap_err();
        assert!(matches!(err, DeliveryError::NoNextStage), "{err}");
    }
);

impl Fx {
    /// A subtask of the running task `x` (which has a linked PR, so work of its own): Axle
    /// puts a new parent above `x`. The subtask, claimed by the owner, and the parent's id.
    async fn split(&self, x: &Task) -> (Task, TaskId) {
        let child = self
            .svc
            .create(
                Caller::Agent(&self.owner),
                NewTask {
                    project_id: self.project.id,
                    parent_id: Some(x.id),
                    title: "write the docs".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        let p = child.parent_id.expect("a subtask");
        assert_ne!(p, x.id, "a parent was inserted above the running task");
        self.svc.claim(&self.owner, child.id).await.unwrap();
        (self.get(child.id).await, p)
    }
}

store_matrix!(auto_parent_waits_for_delivering_child, |store: Arc<
    dyn Store,
>| async move {
    use DeliveryStage::*;
    let fx = Fx::new(store).await;
    fx.stages(&[InPr, Merged]).await;
    let x = fx.claimed("build the api", None).await;
    fx.link(x.id, 41).await;
    let (c, p) = fx.split(&x).await;

    assert_eq!(
        fx.complete(x.id, T1).await.1,
        CompletionTarget::Delivering(InPr)
    );
    assert_eq!(fx.complete(c.id, T1).await.1, CompletionTarget::Done);
    // A delivering child is still open: the parent waits, claimed.
    assert_eq!(fx.get(p).await.status, TaskStatus::Claimed);
    assert!(!fx.kinds(p).await.contains(&TaskEventKind::ChildrenComplete));

    fx.deliver(x.id, T2).await;
    let parent = fx.get(p).await;
    assert_eq!(parent.status, TaskStatus::Done);
    assert_eq!(parent.done_at, Some(T2));
    assert!(fx.kinds(p).await.contains(&TaskEventKind::ChildrenComplete));
});

store_matrix!(expected_prs_keeps_auto_parent_open, |store| async move {
    let fx = Fx::new(store).await;
    fx.stages(&[DeliveryStage::InPr, DeliveryStage::Merged])
        .await;
    let x = fx.claimed("build the api", None).await;
    fx.link(x.id, 42).await;
    let (child, parent) = fx.split(&x).await;
    fx.svc
        .edit_with_options(&fx.owner, parent, None, None, None, false, Some(Some(2)))
        .await
        .unwrap();
    fx.link(parent, 43).await;
    fx.complete(x.id, T1).await;
    fx.deliver(x.id, T1).await;
    fx.complete(child.id, T2).await;
    assert_eq!(fx.get(parent).await.status, TaskStatus::Claimed);
});

store_matrix!(auto_parent_with_own_pr_goes_delivering, |store: Arc<
    dyn Store,
>| async move {
    use DeliveryStage::*;
    let fx = Fx::new(store).await;
    fx.stages(&[InPr, Merged]).await;
    let x = fx.claimed("build the api", None).await;
    fx.link(x.id, 42).await;
    let (c, p) = fx.split(&x).await;
    // Someone links a PR to the parent itself.
    fx.link(p, 43).await;

    fx.complete(x.id, T1).await;
    fx.deliver(x.id, T1).await;
    assert_eq!(fx.get(p).await.status, TaskStatus::Claimed);
    fx.complete(c.id, T2).await;

    // Its own PR is short of the last stage: it delivers, like `task_complete` would.
    let parent = fx.get(p).await;
    assert_eq!(parent.status, TaskStatus::Delivering);
    assert_eq!(parent.delivery_stage, Some(InPr));
    assert_eq!(parent.done_at, None);
    assert_eq!(parent.lease_expires_at, None);
    let finish = last_of(&fx.store.task_events(p).await.unwrap(), TaskEventKind::Done);
    assert_eq!(finish.payload.unwrap()["delivering"], "in_pr");

    // Its PR merging finishes it.
    fx.deliver(p, T3).await;
    assert_eq!(fx.get(p).await.status, TaskStatus::Done);
});

impl Fx {
    /// Autonomy's "no progress" block on `task`, which the owner holds `claimed`.
    async fn autonomy_block(&self, task: TaskId) {
        let t = self.get(task).await;
        let blocked = self
            .svc
            .block_for_autonomy(task, self.owner.session.id, t.version, 3, T0)
            .await
            .unwrap()
            .expect("autonomy blocks it");
        assert_eq!(blocked.status, TaskStatus::Blocked);
    }

    /// A subtask of `parent`, left open.
    async fn open_child(&self, title: &str, parent: TaskId) -> Task {
        self.svc
            .create(
                Caller::Agent(&self.owner),
                NewTask {
                    project_id: self.project.id,
                    parent_id: Some(parent),
                    title: title.into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
    }
}

store_matrix!(autonomy_blocked_auto_parent_finishes, |store: Arc<
    dyn Store,
>| async move {
    use DeliveryStage::*;
    let fx = Fx::new(store).await;
    fx.stages(&[InPr, Merged]).await;
    let x = fx.claimed("build the api", None).await;
    fx.link(x.id, 44).await;
    let (c, p) = fx.split(&x).await;
    fx.complete(x.id, T1).await;
    fx.deliver(x.id, T1).await;
    // Autonomy stops the parent while its last subtask sits open; then it is taken on.
    fx.svc.force_release(c.id).await.unwrap();
    fx.autonomy_block(p).await;
    fx.svc.claim(&fx.owner, c.id).await.unwrap();
    assert_eq!(fx.get(p).await.status, TaskStatus::Blocked);
    fx.complete(c.id, T2).await;
    // The last child closed: autonomy's block is lifted and the parent finishes on its own.
    let parent = fx.get(p).await;
    assert_eq!(parent.status, TaskStatus::Done);
    assert_eq!(parent.block, None);
});

store_matrix!(autonomy_blocked_parent_goes_to_review, |store: Arc<
    dyn Store,
>| async move {
    let fx = Fx::new(store).await;
    let parent = fx.claimed("parent", None).await;
    let child = fx.open_child("child", parent.id).await;
    fx.autonomy_block(parent.id).await;
    fx.svc.claim(&fx.owner, child.id).await.unwrap();

    fx.complete(child.id, T1).await;
    let parent = fx.get(parent.id).await;
    assert_eq!(parent.status, TaskStatus::Review);
    assert_eq!(parent.block, None);
    assert!(
        fx.kinds(parent.id)
            .await
            .contains(&TaskEventKind::ChildrenComplete)
    );
});

store_matrix!(
    a_deliberate_parent_block_stays,
    |store: Arc<dyn Store>| async move {
        let fx = Fx::new(store).await;
        // Blocked by its agent.
        let agent = fx.claimed("agent-blocked", None).await;
        let a_child = fx.claimed("child a", Some(agent.id)).await;
        fx.svc
            .block(&fx.owner, agent.id, "waiting on the design")
            .await
            .unwrap();
        // Blocked by autonomy, then the block was edited.
        let edited = fx.claimed("edited", None).await;
        let e_child = fx.open_child("child e", edited.id).await;
        fx.autonomy_block(edited.id).await;
        fx.svc.claim(&fx.owner, e_child.id).await.unwrap();
        fx.svc
            .block(&fx.owner, edited.id, "waiting on the owner")
            .await
            .unwrap();

        fx.complete(a_child.id, T1).await;
        fx.complete(e_child.id, T1).await;
        for (id, reason) in [
            (agent.id, "waiting on the design"),
            (edited.id, "waiting on the owner"),
        ] {
            let t = fx.get(id).await;
            assert_eq!(t.status, TaskStatus::Blocked);
            assert_eq!(t.block.unwrap().reason, reason);
            assert!(
                fx.kinds(id)
                    .await
                    .contains(&TaskEventKind::ChildrenComplete)
            );
        }
    }
);

/// What a parent autonomy blocked was left as when its last children closed before the parent
/// rule lifted such blocks (#468): the children `done` without the rule running.
async fn close_without_rule(raw: &common::RawDb, tasks: &[TaskId]) {
    for t in tasks {
        raw.execute(&format!(
            "UPDATE tasks SET status = 'done', lease_expires_at = NULL WHERE id = '{t}'"
        ))
        .await;
    }
}

// The periodic sweep moves on the parents whose children all closed before #468: a regular
// parent to review, one Axle created finished. A deliberate block and an open child keep the
// parent blocked, and a second sweep changes nothing.
store_matrix_raw!(
    sweep_moves_parents_closed_before_the_rule,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let fx = Fx::new(store).await;
        // Regular parent, autonomy's block, every child closed.
        let regular = fx.claimed("regular", None).await;
        let r_child = fx.open_child("child r", regular.id).await;
        fx.autonomy_block(regular.id).await;
        // A parent Axle created, autonomy's block, both children closed.
        let x = fx.claimed("build the api", None).await;
        fx.link(x.id, 44).await;
        let (c, auto) = fx.split(&x).await;
        fx.svc.force_release(x.id).await.unwrap();
        fx.svc.force_release(c.id).await.unwrap();
        fx.autonomy_block(auto).await;
        // Blocked by its agent, every child closed.
        let agent = fx.claimed("agent-blocked", None).await;
        let a_child = fx.open_child("child a", agent.id).await;
        fx.svc
            .block(&fx.owner, agent.id, "waiting on the design")
            .await
            .unwrap();
        // Autonomy's block, one child still open.
        let open = fx.claimed("open", None).await;
        let o_done = fx.open_child("child o1", open.id).await;
        let o_open = fx.open_child("child o2", open.id).await;
        fx.autonomy_block(open.id).await;
        close_without_rule(&raw, &[r_child.id, x.id, c.id, a_child.id, o_done.id]).await;
        for id in [regular.id, auto, agent.id, open.id] {
            assert_eq!(fx.get(id).await.status, TaskStatus::Blocked);
        }
        let agent_version = fx.get(agent.id).await.version;

        assert_eq!(fx.svc.sweep_closed_parents().await.unwrap(), 2);
        let regular = fx.get(regular.id).await;
        assert_eq!(regular.status, TaskStatus::Review);
        assert_eq!(regular.block, None);
        assert!(
            fx.kinds(regular.id)
                .await
                .contains(&TaskEventKind::ChildrenComplete)
        );
        let auto = fx.get(auto).await;
        assert_eq!(auto.status, TaskStatus::Done);
        assert_eq!(auto.block, None);
        let agent = fx.get(agent.id).await;
        assert_eq!(agent.status, TaskStatus::Blocked);
        assert_eq!(
            agent.version, agent_version,
            "a deliberate block is not touched"
        );
        assert_eq!(agent.block.unwrap().reason, "waiting on the design");
        assert_eq!(fx.get(open.id).await.status, TaskStatus::Blocked);
        assert_eq!(fx.get(o_open.id).await.status, TaskStatus::Open);

        let events = fx.kinds(regular.id).await.len();
        assert_eq!(fx.svc.sweep_closed_parents().await.unwrap(), 0);
        assert_eq!(fx.kinds(regular.id).await.len(), events);
        assert!(
            !fx.kinds(agent.id)
                .await
                .contains(&TaskEventKind::ChildrenComplete)
        );
    }
);

// A done task takes a late link while its own PR has not merged; the task stays done. A
// merged one and a cancelled one refuse.
store_matrix_raw!(
    link_refusal_on_done_task,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let fx = Fx::new(store).await;

        // Done, no stage yet: linked, stage in_pr, still done.
        let bare = fx.claimed("bare", None).await;
        fx.complete(bare.id, T0).await;
        let LinkOutcome::Linked { task, .. } = fx.link(bare.id, 21).await else {
            panic!("a done task without a stage takes a link");
        };
        assert_eq!(task.status, TaskStatus::Done);
        assert_eq!(task.delivery_stage, Some(DeliveryStage::InPr));
        assert!(task.done_at.is_some());
        assert!(fx.kinds(bare.id).await.contains(&TaskEventKind::PrLinked));
        assert!(matches!(
            fx.link(bare.id, 21).await,
            LinkOutcome::Unchanged(_)
        ));

        // Done at in_pr: another PR joins the stack.
        let in_pr = fx.claimed("in pr", None).await;
        assert!(matches!(
            fx.link(in_pr.id, 22).await,
            LinkOutcome::Linked { .. }
        ));
        fx.complete(in_pr.id, T0).await;
        assert_eq!(fx.get(in_pr.id).await.status, TaskStatus::Done);
        let LinkOutcome::Linked { task, of, .. } = fx.link(in_pr.id, 23).await else {
            panic!("a done task at in_pr takes a link");
        };
        assert_eq!((task.status, of), (TaskStatus::Done, 2));

        // Done at merged: refused.
        let merged = fx.claimed("merged", None).await;
        assert!(matches!(
            fx.link(merged.id, 24).await,
            LinkOutcome::Linked { .. }
        ));
        fx.complete(merged.id, T0).await;
        reach_stage(&raw, merged.id, DeliveryStage::Merged).await;
        assert_eq!(
            fx.link(merged.id, 25).await,
            LinkOutcome::AlreadyMerged { number: Some(24) }
        );

        // Cancelled: refused.
        let dropped = fx.claimed("dropped", None).await;
        fx.svc.cancel(Caller::Human, dropped.id).await.unwrap();
        assert_eq!(
            fx.link(dropped.id, 26).await,
            LinkOutcome::Closed(TaskStatus::Cancelled)
        );
    }
);

// Human-marked Done events have a SQL NULL payload. A later PR must still be recognized as
// a late link by both delivery query backends.
store_matrix_raw!(
    null_payload_done_event_keeps_late_link_in_delivery_tracking,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        use DeliveryStage::*;
        let fx = Fx::new(store).await;
        fx.stages(&[InPr, Merged]).await;
        let task = fx.claimed("human done", None).await;
        fx.complete(task.id, T0).await;
        raw.execute(&format!(
            "UPDATE task_events SET payload = NULL WHERE task_id = '{}' AND kind = 'done'",
            task.id
        ))
        .await;
        assert!(
            fx.store
                .task_events(task.id)
                .await
                .unwrap()
                .iter()
                .any(|event| event.kind == TaskEventKind::Done && event.payload.is_none())
        );

        assert!(matches!(
            fx.link(task.id, 91).await,
            LinkOutcome::Linked { .. }
        ));
        let in_flight = fx.store.delivery_in_flight().await.unwrap();
        assert!(
            in_flight
                .iter()
                .any(|row| row.task.id == task.id && row.pr.number == Some(91)),
            "the late link stays in flight when the latest Done payload is NULL"
        );
        assert!(
            fx.store
                .followed_pr_repos(T2)
                .await
                .unwrap()
                .contains(&(fx.project.id, "reyemtech/axle".to_string())),
            "the late link's repository remains followed"
        );
    }
);

impl Dx {
    /// A registered GitHub project for `repo` (`owner/name`).
    async fn registered(&self, repo: &str) -> Project {
        self.fx
            .store
            .upsert_project(&format!("github.com/{repo}"), repo, T0)
            .await
            .unwrap()
    }

    async fn projects_added(&self, task: TaskId) -> usize {
        self.fx
            .kinds(task)
            .await
            .into_iter()
            .filter(|k| *k == TaskEventKind::ProjectsAdded)
            .count()
    }

    async fn pr_project(&self, task: TaskId, url: &str) -> axle::domain::ProjectId {
        let prs = self.fx.store.task_prs(&[task]).await.unwrap();
        prs.iter().find(|p| p.url == url).unwrap().project_id
    }
}

// A PR in a participating project's repo links and is stored under that project; nothing
// is added.
store_matrix!(link_through_participating_project, |store: Arc<
    dyn Store,
>| async move {
    let dx = Dx::new(store).await;
    let other = dx.registered("acme/other").await;
    let task = dx.fx.claimed("work", None).await;
    dx.fx
        .svc
        .add_projects(Caller::Human, task.id, &[other.id])
        .await
        .unwrap();
    assert_eq!(dx.projects_added(task.id).await, 1);
    dx.svc
        .link_pr(
            Caller::Agent(&dx.fx.owner),
            task.id,
            "https://github.com/Acme/Other/pull/3",
        )
        .await
        .unwrap();
    let url = "https://github.com/acme/other/pull/3";
    assert_eq!(dx.pr_project(task.id, url).await, other.id);
    let pr = dx.fx.store.task_pr(task.id).await.unwrap().unwrap();
    assert_eq!(pr.repo, "acme/other");
    assert_eq!(dx.projects_added(task.id).await, 1);
    // The task's own repo still links under its own project.
    dx.svc
        .link_pr(Caller::Agent(&dx.fx.owner), task.id, &pr_url(4))
        .await
        .unwrap();
    assert_eq!(dx.pr_project(task.id, &pr_url(4)).await, dx.fx.project.id);
});

// A PR in a registered project's repo that does not take part yet adds that project (with
// its event and thread note) and links.
store_matrix!(
    link_adds_registered_project,
    |store: Arc<dyn Store>| async move {
        let dx = Dx::new(store).await;
        let saas = dx.registered("hivepipe/saas").await;
        let task = dx.fx.claimed("work", None).await;
        let linked = dx
            .svc
            .link_pr(
                Caller::Agent(&dx.fx.owner),
                task.id,
                "https://github.com/HivePipe/saas/pull/1",
            )
            .await
            .unwrap();
        assert_eq!(
            dx.fx.store.task_projects(task.id).await.unwrap(),
            vec![saas.id]
        );
        assert_eq!(
            linked,
            dx.fx.get(task.id).await,
            "the task as both writes left it"
        );
        let added = dx
            .fx
            .store
            .task_events(task.id)
            .await
            .unwrap()
            .into_iter()
            .find(|e| e.kind == TaskEventKind::ProjectsAdded)
            .expect("projects_added recorded");
        assert_eq!(
            added.actor,
            Actor::Agent(dx.fx.owner.agent.id, dx.fx.owner.session.id)
        );
        assert_eq!(
            dx.pr_project(task.id, "https://github.com/hivepipe/saas/pull/1")
                .await,
            saas.id
        );
        // Linking again adds nothing more.
        dx.svc
            .link_pr(
                Caller::Agent(&dx.fx.owner),
                task.id,
                "https://github.com/hivepipe/saas/pull/1",
            )
            .await
            .unwrap();
        assert_eq!(dx.projects_added(task.id).await, 1);
    }
);

// A repo whose only project has a key with more path (a monorepo folder) is registered.
store_matrix!(link_adds_monorepo_folder_project, |store: Arc<
    dyn Store,
>| async move {
    let dx = Dx::new(store).await;
    let web = dx.registered("acme/mono/web").await;
    let task = dx.fx.claimed("work", None).await;
    dx.svc
        .link_pr(
            Caller::Agent(&dx.fx.owner),
            task.id,
            "https://github.com/acme/mono/pull/8",
        )
        .await
        .unwrap();
    assert_eq!(
        dx.fx.store.task_projects(task.id).await.unwrap(),
        vec![web.id]
    );
});

// A repo no project has is refused with its own message, and nothing is written.
store_matrix!(link_unregistered_repo, |store: Arc<dyn Store>| async move {
    let dx = Dx::new(store).await;
    let task = dx.fx.claimed("work", None).await;
    let err = dx
        .svc
        .link_pr(
            Caller::Agent(&dx.fx.owner),
            task.id,
            "https://github.com/HivePipe/saas/pull/1",
        )
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "github.com/hivepipe/saas isn't an Axle project yet: register it (Projects in the UI, \
         or the GitHub App sync), then link again"
    );
    assert!(dx.fx.store.task_pr(task.id).await.unwrap().is_none());
    assert!(dx.fx.store.task_projects(task.id).await.unwrap().is_empty());
});

// A subtask links through its top-level task's projects, and a new project is added to the
// top-level task, never to the subtask.
store_matrix!(subtask_links_through_parent_projects, |store: Arc<
    dyn Store,
>| async move {
    let dx = Dx::new(store).await;
    let other = dx.registered("acme/other").await;
    let third = dx.registered("acme/third").await;
    let parent = dx.fx.claimed("parent", None).await;
    dx.fx
        .svc
        .add_projects(Caller::Human, parent.id, &[other.id])
        .await
        .unwrap();
    let child = dx.fx.claimed("child", Some(parent.id)).await;
    let mid = dx.fx.claimed("mid", Some(child.id)).await;
    dx.svc
        .link_pr(
            Caller::Agent(&dx.fx.owner),
            mid.id,
            "https://github.com/acme/other/pull/5",
        )
        .await
        .unwrap();
    assert_eq!(
        dx.pr_project(mid.id, "https://github.com/acme/other/pull/5")
            .await,
        other.id
    );
    assert_eq!(dx.projects_added(parent.id).await, 1);
    dx.svc
        .link_pr(
            Caller::Agent(&dx.fx.owner),
            mid.id,
            "https://github.com/acme/third/pull/6",
        )
        .await
        .unwrap();
    assert_eq!(
        dx.fx.store.task_projects(parent.id).await.unwrap().len(),
        2,
        "the new project joins the top-level task"
    );
    assert!(
        dx.fx
            .store
            .task_projects(parent.id)
            .await
            .unwrap()
            .contains(&third.id)
    );
    assert!(dx.fx.store.task_projects(mid.id).await.unwrap().is_empty());
    assert!(
        dx.fx
            .store
            .task_projects(child.id)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(dx.projects_added(parent.id).await, 2);
});

// The hivepipe case: a done task links its PR in another registered repo late; it stays
// done, the project is added, and the PR can be unlinked again. A cancelled task refuses.
store_matrix!(done_task_links_late, |store: Arc<dyn Store>| async move {
    let dx = Dx::new(store).await;
    let saas = dx.registered("hivepipe/saas").await;
    let task = dx.fx.claimed("work", None).await;
    dx.fx.complete(task.id, T0).await;
    let me = Caller::Agent(&dx.fx.owner);
    let url = "https://github.com/HivePipe/saas/pull/1";
    let linked = dx.svc.link_pr(me, task.id, url).await.unwrap();
    assert_eq!(linked.status, TaskStatus::Done);
    assert_eq!(linked.delivery_stage, Some(DeliveryStage::InPr));
    assert_eq!(
        dx.fx.store.task_projects(task.id).await.unwrap(),
        vec![saas.id]
    );
    assert_eq!(dx.projects_added(task.id).await, 1);

    let req = dx.svc.prepare_unlink(me, task.id, url).await.unwrap();
    let after = dx.svc.unlink_prepared(&req).await.unwrap();
    assert_eq!(after.status, TaskStatus::Done);
    assert!(dx.fx.store.task_pr(task.id).await.unwrap().is_none());

    let dropped = dx.fx.claimed("dropped", None).await;
    dx.fx.svc.cancel(Caller::Human, dropped.id).await.unwrap();
    let err = dx.svc.link_pr(me, dropped.id, url).await.unwrap_err();
    assert!(
        matches!(
            err,
            DeliveryError::Task(TaskError::Closed(TaskStatus::Cancelled))
        ),
        "{err}"
    );
});

// A late link with delivery stages reopens tracking: its PR's stages move it forward to the
// last enabled stage, and the PR stays followed (in flight) until then.
store_matrix!(done_task_late_link_advances_stages, |store: Arc<
    dyn Store,
>| async move {
    let fx = Fx::new(store.clone()).await;
    fx.stages(&[
        DeliveryStage::InPr,
        DeliveryStage::Merged,
        DeliveryStage::Released,
    ])
    .await;
    let task = fx.claimed("work", None).await;
    let (done, target) = fx.complete(task.id, T0).await;
    assert_eq!(done.status, TaskStatus::Done);
    assert!(matches!(target, CompletionTarget::Done));
    assert_eq!(
        store.ack_done_tasks(&[task.id], T1).await.unwrap(),
        vec![task.id]
    );
    assert_eq!(fx.get(task.id).await.acked_at, Some(T1));
    // Done without a PR: no stage moves it.
    assert!(
        fx.advance(task.id, DeliveryStage::Merged, T1)
            .await
            .is_none()
    );
    assert!(store.delivery_in_flight().await.unwrap().is_empty());

    assert!(matches!(
        fx.link(task.id, 7).await,
        LinkOutcome::Linked { task: ref linked, .. } if linked.status == TaskStatus::Delivering
    ));
    assert_eq!(
        fx.get(task.id).await.acked_at,
        None,
        "delivery has a fresh completion to acknowledge"
    );
    let in_flight = |rows: Vec<axle::store::InFlight>| {
        rows.iter()
            .filter(|f| f.task.id == task.id)
            .map(|f| f.pr.number)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        in_flight(store.delivery_in_flight().await.unwrap()),
        vec![Some(7)],
        "the late link starts delivery tracking"
    );
    let followed = vec![(fx.project.id, "reyemtech/axle".to_string())];
    assert_eq!(
        store
            .followed_pr_repos(T3 + time::Duration::hours(1))
            .await
            .unwrap(),
        followed,
        "its repository is read past the settled window"
    );

    // A release or deploy naming the late link's merge commit finds the task.
    store
        .update_pr_snapshot(
            &axle::store::PrSnapshot {
                repo: "reyemtech/axle".into(),
                number: 7,
                state: axle::domain::PrState::Merged,
                title: "late".into(),
                head_ref: "feat/late".into(),
                head_sha: "h7".into(),
                base_ref: "main".into(),
                default_branch: Some("main".into()),
                merged_at: Some(T2),
                merge_commit_sha: Some("abcdef1234".into()),
                mergeable: None,
                opened_at: None,
            },
            T2,
        )
        .await
        .unwrap()
        .expect("the late link's row");
    assert_eq!(
        store
            .tasks_by_merge_sha(fx.project.id, "abcdef1")
            .await
            .unwrap(),
        vec![task.id]
    );
    let merged = fx
        .advance(task.id, DeliveryStage::Merged, T2)
        .await
        .expect("a late link moves the delivering task's stage");
    assert!(!merged.delivered);
    assert_eq!(merged.task.status, TaskStatus::Delivering);
    assert_eq!(merged.task.delivery_stage, Some(DeliveryStage::Merged));
    assert_eq!(
        merged.task.done_at, None,
        "delivery clears the prior done time"
    );
    assert_eq!(
        in_flight(store.delivery_in_flight().await.unwrap()),
        vec![Some(7)],
        "still followed until the last stage"
    );

    let released = fx
        .advance(task.id, DeliveryStage::Released, T3)
        .await
        .expect("released");
    assert!(released.delivered);
    assert_eq!(released.task.status, TaskStatus::Done);
    assert_eq!(released.task.delivery_stage, Some(DeliveryStage::Released));
    assert_eq!(released.task.done_at, Some(T3));
    assert_eq!(
        released.task.acked_at, None,
        "the prior completion acknowledgment was cleared"
    );
    assert!(
        in_flight(store.delivery_in_flight().await.unwrap()).is_empty(),
        "at the last stage it is no longer in flight"
    );
    assert_eq!(
        store.followed_pr_repos(T3).await.unwrap(),
        followed,
        "settled: read a while longer"
    );
    assert!(
        store
            .followed_pr_repos(T3 + time::Duration::hours(1))
            .await
            .unwrap()
            .is_empty(),
        "then no longer"
    );
    let events = store.task_events(task.id).await.unwrap();
    assert_eq!(delivered_notes(&events).len(), 1, "delivery completes once");
    let reached = events
        .iter()
        .filter(|e| e.kind == TaskEventKind::StageReached)
        .count();
    assert_eq!(reached, 2);
    let stored = store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(stored.status, TaskStatus::Done);

    // A cancelled task never moves, linked or not.
    let dropped = fx.claimed("dropped", None).await;
    fx.link(dropped.id, 8).await;
    fx.svc.cancel(Caller::Human, dropped.id).await.unwrap();
    assert!(
        fx.advance(dropped.id, DeliveryStage::Merged, T3)
            .await
            .is_none()
    );
});

// A done task whose PR was linked before it was done (Mark done skipped its stages) is not
// moved or followed: only a late link is.
store_matrix!(done_task_early_link_not_followed, |store: Arc<
    dyn Store,
>| async move {
    let fx = Fx::new(store.clone()).await;
    fx.stages(&[DeliveryStage::InPr, DeliveryStage::Merged])
        .await;
    let task = fx.delivering("work", None, 9).await;
    fx.deliver(task.id, T2).await;
    assert!(
        fx.advance(task.id, DeliveryStage::Merged, T3)
            .await
            .is_none()
    );
    assert!(
        store
            .delivery_in_flight()
            .await
            .unwrap()
            .iter()
            .all(|f| f.task.id != task.id)
    );
});

/// A task done at `T0` with PR `#n` linked at `T1` while its project had no stages: what a
/// late link wrote before links started delivery. The project then gets `stages`.
async fn old_late_link(fx: &Fx, title: &str, n: i64) -> Task {
    let task = fx.claimed(title, None).await;
    let (done, _) = fx.complete(task.id, T0).await;
    assert_eq!(done.status, TaskStatus::Done);
    assert!(matches!(
        fx.link(task.id, n).await,
        LinkOutcome::Linked { task: ref t, .. } if t.status == TaskStatus::Done
    ));
    task
}

/// GitHub's snapshot of PR `#n`: `state` (`open`, `merged`, `closed`), taken at `at`.
async fn observed(store: &dyn Store, n: i64, state: &str, at: time::OffsetDateTime) {
    store
        .upsert_pr_snapshot(&axle::store::SnapshotWrite {
            key: &axle::store::PrKey {
                forge: "github".into(),
                host: "github.com".into(),
                repo_path: "reyemtech/axle".into(),
                number: n,
            },
            head_sha: "aaa",
            base_sha: "base",
            state,
            draft: false,
            ci: "passing",
            merge_state: "clean",
            patch_hash: None,
            snapshot: &serde_json::json!({}),
            credential: "env:AXL_GITHUB_TOKEN",
            taken_at: at,
        })
        .await
        .unwrap();
}

fn resumed_events(events: &[axle::domain::TaskEvent]) -> usize {
    events
        .iter()
        .filter(|e| {
            e.kind == TaskEventKind::PrLinked
                && e.payload.as_ref().and_then(|p| p.get("resumed")).is_some()
        })
        .count()
}

// A done task whose open PR was linked after it was done, before links started delivery,
// moves into delivering once, as a late link does now; a second pass changes nothing.
store_matrix!(resume_late_links_moves_old_late_link_once, |store: Arc<
    dyn Store,
>| async move {
    use DeliveryStage::*;
    let fx = Fx::new(store.clone()).await;
    let task = old_late_link(&fx, "done before its PR", 7).await;
    fx.stages(&[InPr, Merged]).await;
    assert_eq!(
        store.ack_done_tasks(&[task.id], T1).await.unwrap(),
        vec![task.id]
    );
    assert_eq!(fx.get(task.id).await.status, TaskStatus::Done);
    // Only a snapshot taken since `since` that shows the PR open counts.
    observed(&*store, 7, "open", T1).await;
    assert!(
        store
            .resume_late_links("github.com", T2, T2)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        fx.get(task.id).await.status,
        TaskStatus::Done,
        "a stale snapshot"
    );
    observed(&*store, 7, "open", T2).await;

    let moved = store.resume_late_links("github.com", T2, T2).await.unwrap();
    assert_eq!(
        moved.iter().map(|t| t.id).collect::<Vec<_>>(),
        vec![task.id]
    );
    let now = fx.get(task.id).await;
    assert_eq!(now.status, TaskStatus::Delivering);
    assert_eq!(now.done_at, None);
    assert_eq!(now.acked_at, None);
    assert_eq!(now.delivery_stage, Some(InPr));
    assert!(
        store
            .delivery_in_flight()
            .await
            .unwrap()
            .iter()
            .any(|f| f.task.id == task.id && f.pr.number == Some(7)),
        "its PR is followed as a delivering task's"
    );
    let events = store.task_events(task.id).await.unwrap();
    assert_eq!(resumed_events(&events), 1);
    let done = events
        .iter()
        .filter(|e| matches!(e.kind, TaskEventKind::Done | TaskEventKind::Delivered))
        .count();
    assert_eq!(done, 1, "no completion or delivery event is added");

    assert!(
        store
            .resume_late_links("github.com", T3, T2)
            .await
            .unwrap()
            .is_empty()
    );
    let events = store.task_events(task.id).await.unwrap();
    assert_eq!(resumed_events(&events), 1, "a second pass is a no-op");

    // Delivery then completes it as it does a late link.
    let merged = fx.advance(task.id, Merged, T3).await.expect("merged");
    assert!(merged.delivered);
    assert_eq!(merged.task.status, TaskStatus::Done);
});

// A task completed while its project had no stages, whose PR was linked before it was done
// and is still open, moves into delivering once stages are turned on; a second pass is a
// no-op.
store_matrix!(
    resume_moves_task_done_before_stages_enabled,
    |store: Arc<dyn Store>| async move {
        use DeliveryStage::*;
        let fx = Fx::new(store.clone()).await;
        let task = fx.claimed("done while delivery was off", None).await;
        fx.link(task.id, 7).await;
        let (done, target) = fx.complete(task.id, T2).await;
        assert_eq!(done.status, TaskStatus::Done);
        assert_eq!(target, CompletionTarget::Done);
        fx.stages(&[InPr, Merged]).await;
        assert_eq!(
            fx.get(task.id).await.status,
            TaskStatus::Done,
            "saving stages alone does not move it"
        );
        observed(&*store, 7, "open", T3).await;

        let moved = store.resume_late_links("github.com", T3, T3).await.unwrap();
        assert_eq!(
            moved.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![task.id]
        );
        let now = fx.get(task.id).await;
        assert_eq!(now.status, TaskStatus::Delivering);
        assert_eq!(now.done_at, None);
        assert_eq!(now.delivery_stage, Some(InPr));
        assert!(
            store
                .delivery_in_flight()
                .await
                .unwrap()
                .iter()
                .any(|f| f.task.id == task.id && f.pr.number == Some(7))
        );
        let events = store.task_events(task.id).await.unwrap();
        assert_eq!(resumed_events(&events), 1);

        assert!(
            store
                .resume_late_links("github.com", T3, T3)
                .await
                .unwrap()
                .is_empty()
        );
        let events = store.task_events(task.id).await.unwrap();
        assert_eq!(resumed_events(&events), 1, "a second pass is a no-op");
        assert_eq!(fx.get(task.id).await.status, TaskStatus::Delivering);
    }
);

// A task the human marked done with its PR still open stays done, and so does a task done
// while delivery was off whose PR the snapshot shows merged.
store_matrix!(resume_skips_marked_done_and_merged, |store: Arc<
    dyn Store,
>| async move {
    use DeliveryStage::*;
    let fx = Fx::new(store.clone()).await;
    let merged = fx.claimed("merged while delivery was off", None).await;
    fx.link(merged.id, 8).await;
    fx.complete(merged.id, T2).await;
    fx.stages(&[InPr, Merged]).await;
    let marked = fx.delivering("marked done", None, 9).await;
    assert_eq!(fx.deliver(marked.id, T2).await.status, TaskStatus::Done);
    observed(&*store, 8, "merged", T3).await;
    observed(&*store, 9, "open", T3).await;

    assert!(
        store
            .resume_late_links("github.com", T3, T3)
            .await
            .unwrap()
            .is_empty()
    );
    for id in [merged.id, marked.id] {
        assert_eq!(fx.get(id).await.status, TaskStatus::Done);
        let events = store.task_events(id).await.unwrap();
        assert_eq!(resumed_events(&events), 0);
    }
});

// A task completed in an In PR-only project (delivery on, the PR at the last stage) stays done
// when Merged is turned on, and so does one the human marked done while delivery was off.
store_matrix!(resume_skips_done_with_delivery_on, |store: Arc<
    dyn Store,
>| async move {
    use DeliveryStage::*;
    let fx = Fx::new(store.clone()).await;
    let human = fx.claimed("marked done while delivery was off", None).await;
    // Linked at T0, the service clock's time, so not after the human's done.
    store
        .link_pr(&LinkPrRequest {
            now: T0,
            ..fx.link_req(human.id, 10)
        })
        .await
        .unwrap();
    fx.svc
        .mark_done_by_human(human.id, None, axle::service::tasks::DoneScope::Only)
        .await
        .unwrap();
    fx.stages(&[InPr]).await;
    let in_pr = fx.claimed("done at In PR", None).await;
    fx.link(in_pr.id, 11).await;
    let (done, target) = fx.complete(in_pr.id, T2).await;
    assert_eq!(done.status, TaskStatus::Done);
    assert_eq!(target, CompletionTarget::Done);
    fx.stages(&[InPr, Merged]).await;
    observed(&*store, 10, "open", T3).await;
    observed(&*store, 11, "open", T3).await;

    let moved = store.resume_late_links("github.com", T3, T3).await.unwrap();
    assert_eq!(
        moved.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(),
        Vec::<&str>::new()
    );
    for id in [human.id, in_pr.id] {
        assert_eq!(fx.get(id).await.status, TaskStatus::Done);
    }
});

// A late link whose PR merged or closed stays as it is.
store_matrix_raw!(
    resume_late_links_skips_ended_prs,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        use DeliveryStage::*;
        let fx = Fx::new(store.clone()).await;
        let merged = old_late_link(&fx, "merged late link", 7).await;
        let closed = old_late_link(&fx, "closed late link", 8).await;
        fx.stages(&[InPr, Merged, Released]).await;
        raw.execute("UPDATE task_prs SET state = 'merged' WHERE number = 7")
            .await;
        raw.execute("UPDATE task_prs SET state = 'closed' WHERE number = 8")
            .await;
        observed(&*store, 7, "merged", T2).await;
        observed(&*store, 8, "closed", T2).await;
        assert!(
            store
                .resume_late_links("github.com", T2, T2)
                .await
                .unwrap()
                .is_empty()
        );
        // A row still open whose fresh snapshot says merged is not resumed either.
        raw.execute("UPDATE task_prs SET state = 'open' WHERE number = 7")
            .await;
        assert!(
            store
                .resume_late_links("github.com", T2, T2)
                .await
                .unwrap()
                .is_empty()
        );
        for id in [merged.id, closed.id] {
            assert_eq!(fx.get(id).await.status, TaskStatus::Done);
            assert_eq!(resumed_events(&store.task_events(id).await.unwrap()), 0);
        }
    }
);

// Normal delivery and a done task without a PR are not late links: nothing moves. (A PR
// linked before a completion made while delivery was off is picked up:
// `resume_moves_task_done_before_stages_enabled`.)
store_matrix!(resume_late_links_leaves_other_done_tasks, |store: Arc<
    dyn Store,
>| async move {
    use DeliveryStage::*;
    let fx = Fx::new(store.clone()).await;
    // Done by hand without any PR.
    let bare = fx.claimed("no PR", None).await;
    fx.complete(bare.id, T0).await;
    fx.stages(&[InPr, Merged]).await;
    // Delivered through its PR.
    let delivered = fx.claimed("delivered", None).await;
    assert!(matches!(
        fx.link(delivered.id, 12).await,
        LinkOutcome::Linked { .. }
    ));
    let (d, _) = fx.complete(delivered.id, T2).await;
    assert_eq!(d.status, TaskStatus::Delivering);
    assert!(
        fx.advance(delivered.id, Merged, T3)
            .await
            .unwrap()
            .delivered
    );

    observed(&*store, 12, "open", T3).await;
    assert!(
        store
            .resume_late_links("github.com", T3, T3)
            .await
            .unwrap()
            .is_empty()
    );
    for id in [bare.id, delivered.id] {
        assert_eq!(fx.get(id).await.status, TaskStatus::Done);
    }
});

// With In PR as the only stage, a late link has already reached the last stage: nothing
// is left to deliver, so the task stays done.
store_matrix!(resume_late_links_needs_a_stage_after_in_pr, |store: Arc<
    dyn Store,
>| async move {
    let fx = Fx::new(store.clone()).await;
    let task = old_late_link(&fx, "in PR only", 7).await;
    fx.stages(&[DeliveryStage::InPr]).await;
    observed(&*store, 7, "open", T2).await;
    assert!(
        store
            .resume_late_links("github.com", T2, T2)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(fx.get(task.id).await.status, TaskStatus::Done);
});

store_matrix_raw!(
    parent_completion_rechecks_child_evidence_under_race,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let pausing = common::pausing_store::PausingStore::new(store.clone());
        let fx = Fx::new(pausing.clone()).await;
        let parent = fx.claimed("coordinator", None).await;
        let child = fx.claimed("builder", Some(parent.id)).await;
        let head = "a".repeat(40);
        let branch = format!("feat/{}-{}", short_id(child.id), short_id(parent.id));
        raw.execute(&format!(
            "UPDATE tasks SET pushed_branch='{branch}', pushed_head='{head}',
        pushed_session=owner_session_id, pushed_unpushed=false, pushed_at=created_at WHERE id='{}'",
            child.id
        ))
        .await;
        let event = |task_id, kind, payload| TaskEvent {
            id: Uuid::now_v7(),
            task_id,
            kind,
            at: T0,
            actor: Actor::Human,
            note: None,
            payload: Some(payload),
        };
        store
            .append_task_event(&event(
                parent.id,
                TaskEventKind::PlanSubmitted,
                serde_json::json!({"specs":[
        {"name":"login","given":"user","when":"login","then":"ok","run":"cargo test login"}]}),
            ))
            .await
            .unwrap();
        store
            .append_task_event(&event(
                parent.id,
                TaskEventKind::PlanApproved,
                serde_json::json!({}),
            ))
            .await
            .unwrap();
        let check = event(
            child.id,
            TaskEventKind::Checked,
            serde_json::json!({"branch":branch,"head":head,"dirty":false,"passed":true,"specs":[
        {"file":short_id(parent.id),"name":"login","run":"cargo test login","passed":true,"expect":"pass"}]}),
        );
        store.append_task_event(&check).await.unwrap();
        fx.complete(child.id, T1).await;
        // The report refers to the parent file; the authoritative push must also
        // be clean and belong to the branch implementing both tasks.
        for invalid in ["pushed_unpushed=true", "pushed_branch='feat/unrelated'"] {
            raw.execute(&format!(
                "UPDATE tasks SET {invalid} WHERE id='{}'",
                child.id
            ))
            .await;
            assert!(
                fx.svc
                    .complete(&fx.owner, parent.id, Completion::default())
                    .await
                    .is_err(),
                "{invalid}"
            );
            raw.execute(&format!(
                "UPDATE tasks SET pushed_unpushed=false, pushed_branch='{branch}' WHERE id='{}'",
                child.id
            ))
            .await;
        }
        for change in ["new check", "new push", "reopened child", "new child"] {
            let mut pause = pausing.pause_at("complete_task");
            let completion = fx.svc.complete(&fx.owner, parent.id, Completion::default());
            tokio::pin!(completion);
            tokio::select! {
                early = &mut completion => panic!("fresh child evidence never reached the completion transaction: {early:?}"),
                () = pause.reached() => {}
            }
            match change {
                // Even a replacement result with the same verdict invalidates the snapshot.
                "new check" => store
                    .append_task_event(&TaskEvent {
                        id: Uuid::now_v7(),
                        at: T1,
                        ..check.clone()
                    })
                    .await
                    .unwrap(),
                "new push" => {
                    raw.execute(&format!(
                        "UPDATE tasks SET pushed_head='{}' WHERE id='{}'",
                        "b".repeat(40),
                        child.id
                    ))
                    .await
                }
                "reopened child" => {
                    raw.execute(&format!(
                        "UPDATE tasks SET status='open', done_at=NULL WHERE id='{}'",
                        child.id
                    ))
                    .await
                }
                "new child" => {
                    fx.open_child("new sibling", parent.id).await;
                }
                _ => unreachable!(),
            }
            pause.resume();
            assert!(completion.await.is_err(), "{change}");
            assert_eq!(fx.get(parent.id).await.status, TaskStatus::Review);
            if matches!(change, "new push" | "reopened child") {
                raw.execute(&format!("UPDATE tasks SET status='done', done_at=created_at, pushed_head='{head}' WHERE id='{}'", child.id)).await;
            }
        }
    }
);
