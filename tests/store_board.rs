#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{ProjectId, SessionId, Task, TaskStatus};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, Completion, DoneScope, NewTask, TaskService};
use axle::store::{DoneFilter, Store, TaskFilter};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-11-27 9:00 UTC);

struct Env {
    clock: Arc<TestClock>,
    svc: TaskService,
    lead: Resolved,
    blocked: Resolved,
    review: Resolved,
    child_done: Resolved,
    open_child: Resolved,
    recent: Resolved,
    old: Resolved,
    acknowledged: Resolved,
    override_done: Resolved,
}

impl Env {
    async fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let svc = TaskService::new(
            store.clone(),
            clock.clone(),
            Duration::hours(12),
            Duration::hours(24),
            Duration::seconds(90),
        );
        let lead = Self::session(&store, &clock, "github.com/acme/lead", "lead").await;
        let blocked = Self::session(&store, &clock, "github.com/acme/blocked", "blocked").await;
        let review = Self::session(&store, &clock, "github.com/acme/review", "review").await;
        let child_done =
            Self::session(&store, &clock, "github.com/acme/child-done", "child-done").await;
        let open_child =
            Self::session(&store, &clock, "github.com/acme/open-child", "open-child").await;
        let recent = Self::session(&store, &clock, "github.com/acme/recent", "recent").await;
        let old = Self::session(&store, &clock, "github.com/acme/old", "old").await;
        let acknowledged = Self::session(
            &store,
            &clock,
            "github.com/acme/acknowledged",
            "acknowledged",
        )
        .await;
        let override_done =
            Self::session(&store, &clock, "github.com/acme/override", "override").await;
        Self {
            clock,
            svc,
            lead,
            blocked,
            review,
            child_done,
            open_child,
            recent,
            old,
            acknowledged,
            override_done,
        }
    }

    async fn session(
        store: &Arc<dyn Store>,
        clock: &Arc<TestClock>,
        project: &str,
        host: &str,
    ) -> Resolved {
        IdentityService::resolve(
            &**store,
            &**clock,
            IdentityInput {
                project_key: Some(project.into()),
                folder: None,
                host: host.into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: common::token(&**store).await,
            },
        )
        .await
        .unwrap()
    }

    fn project(agent: &Resolved) -> ProjectId {
        agent.project.as_ref().unwrap().id
    }

    async fn create(&self, title: &str, parent_id: Option<axle::domain::TaskId>) -> Task {
        self.create_in(Env::project(&self.lead), title, parent_id)
            .await
    }

    async fn create_in(
        &self,
        project_id: ProjectId,
        title: &str,
        parent_id: Option<axle::domain::TaskId>,
    ) -> Task {
        self.svc
            .create(
                Caller::Human,
                NewTask {
                    project_id,
                    parent_id,
                    title: title.into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
    }

    async fn finish(
        &self,
        agent: &Resolved,
        title: &str,
        parent: Option<axle::domain::TaskId>,
        offset: Duration,
    ) -> Task {
        let task = self.create_in(Self::project(agent), title, parent).await;
        self.svc.claim(agent, task.id).await.unwrap();
        let delta = T0 + offset - self.clock.now();
        self.clock.advance(delta);
        self.svc
            .complete(
                agent,
                task.id,
                Completion {
                    summary: "finished".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap()
    }
}

store_matrix!(
    board_project_ids_cover_visible_work_and_done_cutoffs,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store.clone()).await;
        let home = Env::project(&env.lead);
        let blocked_project = Env::project(&env.blocked);
        let review_project = Env::project(&env.review);
        let done_child_project = Env::project(&env.child_done);
        let open_child_project = Env::project(&env.open_child);
        let recent_project = Env::project(&env.recent);
        let old_project = Env::project(&env.old);
        let acknowledged_project = Env::project(&env.acknowledged);
        let override_project = Env::project(&env.override_done);

        env.create("open top-level", None).await;

        // Put each child under an acknowledged Done parent with one distinct participating
        // project. The child status decides whether that otherwise-unrepresented project is
        // returned: blocked and review children count; a plain open child does not.
        let blocked_parent = env.create("blocked parent", None).await;
        env.svc
            .add_projects(Caller::Human, blocked_parent.id, &[blocked_project])
            .await
            .unwrap();
        let blocked_child = env
            .create_in(blocked_project, "blocked child", Some(blocked_parent.id))
            .await;
        env.svc.claim(&env.blocked, blocked_child.id).await.unwrap();
        env.svc
            .block(&env.blocked, blocked_child.id, "waiting")
            .await
            .unwrap();
        env.svc
            .mark_done_by_human(blocked_parent.id, None, DoneScope::Only)
            .await
            .unwrap();
        store
            .ack_done_tasks(&[blocked_parent.id], T0)
            .await
            .unwrap();

        let review_parent = env.create("review parent", None).await;
        env.svc
            .add_projects(Caller::Human, review_parent.id, &[review_project])
            .await
            .unwrap();
        let review_child = env
            .create_in(review_project, "review child", Some(review_parent.id))
            .await;
        env.svc.claim(&env.review, review_child.id).await.unwrap();
        env.svc
            .to_review(&env.review, review_child.id, None)
            .await
            .unwrap();
        env.svc
            .mark_done_by_human(review_parent.id, None, DoneScope::Only)
            .await
            .unwrap();
        store.ack_done_tasks(&[review_parent.id], T0).await.unwrap();

        let open_parent = env.create("open parent", None).await;
        env.svc
            .add_projects(Caller::Human, open_parent.id, &[open_child_project])
            .await
            .unwrap();
        let hidden_open_child = env
            .create_in(open_child_project, "open child", Some(open_parent.id))
            .await;
        env.svc
            .mark_done_by_human(open_parent.id, None, DoneScope::Only)
            .await
            .unwrap();
        store.ack_done_tasks(&[open_parent.id], T0).await.unwrap();

        // An old Done child under an already-acknowledged parent is an auto-acked-unseen summary and
        // adds its parent's otherwise absent participating project.
        let done_child_parent = env.create("done child parent", None).await;
        env.svc
            .add_projects(Caller::Human, done_child_parent.id, &[done_child_project])
            .await
            .unwrap();
        let done_child = env
            .create_in(
                done_child_project,
                "old done child",
                Some(done_child_parent.id),
            )
            .await;
        env.svc.claim(&env.child_done, done_child.id).await.unwrap();
        env.svc
            .mark_done_by_human(done_child_parent.id, None, DoneScope::Only)
            .await
            .unwrap();
        store
            .ack_done_tasks(&[done_child_parent.id], T0)
            .await
            .unwrap();
        env.clock.advance(Duration::days(2));
        env.svc
            .complete(
                &env.child_done,
                done_child.id,
                Completion {
                    summary: "finished".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();

        // Old and recent unacknowledged Done cards belong to the board's two Done sets. A
        // per-project cutoff puts the project's only Done task on the other side of the split;
        // acknowledgement removes a recent Done project from both sets.
        env.finish(&env.old, "old top-level done", None, Duration::days(1))
            .await;
        env.finish(
            &env.override_done,
            "project-cutoff done",
            None,
            Duration::days(3),
        )
        .await;
        env.finish(
            &env.recent,
            "recent top-level done",
            None,
            Duration::days(9),
        )
        .await;
        let acknowledged = env
            .finish(
                &env.acknowledged,
                "acknowledged top-level done",
                None,
                Duration::days(10),
            )
            .await;
        let before_ack = store
            .board_project_ids(&TaskFilter {
                done: DoneFilter::Unseen {
                    since: T0 + Duration::days(5),
                },
                done_since_by_project: vec![(override_project, T0 + Duration::days(2))],
                ..TaskFilter::default()
            })
            .await
            .unwrap();
        assert!(before_ack.contains(&acknowledged_project));
        store
            .ack_done_tasks(&[acknowledged.id], T0 + Duration::days(10))
            .await
            .unwrap();

        for parent in [blocked_parent.id, review_parent.id, open_parent.id] {
            let task = store.get_task(parent).await.unwrap().unwrap();
            assert_eq!(task.status, TaskStatus::Done, "parent {parent}");
            assert!(task.acked_at.is_some(), "parent {parent}");
        }
        assert_eq!(hidden_open_child.parent_id, Some(open_parent.id));

        let visibility = TaskFilter {
            done: DoneFilter::Unseen {
                since: T0 + Duration::days(5),
            },
            done_since_by_project: vec![(override_project, T0 + Duration::days(2))],
            ..TaskFilter::default()
        };
        let mut project_ids = store.board_project_ids(&visibility).await.unwrap();
        project_ids.sort();
        let mut expected = vec![
            home,
            blocked_project,
            review_project,
            done_child_project,
            old_project,
            recent_project,
            override_project,
        ];
        expected.sort();
        assert_eq!(
            project_ids, expected,
            "home={home}, blocked={blocked_project}, review={review_project}, done_child={done_child_project}, open_child={open_child_project}, recent={recent_project}, old={old_project}, acknowledged={acknowledged_project}, override={override_project}"
        );
        assert!(!project_ids.contains(&open_child_project));
        assert!(!project_ids.contains(&acknowledged_project));
        assert_eq!(hidden_open_child.status, TaskStatus::Open);
    }
);

pg_scope_matrix!(
    board_project_ids_are_scope_isolated,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let a_env = Env::new(a.clone()).await;
        let b_env = Env::new(b.clone()).await;
        a_env.create("scope a work", None).await;
        b_env.create("scope b work", None).await;

        let visibility = TaskFilter {
            done: DoneFilter::Unseen { since: T0 },
            ..TaskFilter::default()
        };
        let a_projects = a.board_project_ids(&visibility).await.unwrap();
        let b_projects = b.board_project_ids(&visibility).await.unwrap();
        assert_eq!(a_projects, vec![Env::project(&a_env.lead)]);
        assert_eq!(b_projects, vec![Env::project(&b_env.lead)]);
        assert_ne!(a_projects, b_projects);
    }
);

store_matrix_raw!(
    board_project_ids_exclude_rows_from_another_scope,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let env = Env::new(store.clone()).await;
        let home = Env::project(&env.lead);
        let participating = Env::project(&env.blocked);
        let visible = env.create("default scope work", None).await;
        env.svc
            .add_projects(Caller::Human, visible.id, &[participating])
            .await
            .unwrap();

        // SQLite intentionally supports one scope per database. Seed rows for a second scope
        // directly so this same query-level guard runs on both store backends in the matrix.
        let foreign_scope = uuid::Uuid::new_v4();
        let foreign_project = uuid::Uuid::new_v4();
        let foreign_task = uuid::Uuid::new_v4();
        raw.execute(&format!(
            "INSERT INTO scopes (id, name, created_at)
             VALUES ('{foreign_scope}', 'board-isolation', '2026-11-27T09:00:00Z')"
        ))
        .await;
        raw.execute(&format!(
            "INSERT INTO projects (scope_id, id, key, display_name, created_at)
             VALUES ('{foreign_scope}', '{foreign_project}',
                     'github.com/acme/foreign-board', 'foreign-board',
                     '2026-11-27T09:00:00Z')"
        ))
        .await;
        raw.execute(&format!(
            "INSERT INTO tasks (scope_id, id, project_id, title, status, created_at, updated_at)
             VALUES ('{foreign_scope}', '{foreign_task}', '{foreign_project}',
                     'foreign task', 'open', '2026-11-27T09:00:00Z',
                     '2026-11-27T09:00:00Z')"
        ))
        .await;
        raw.execute(&format!(
            "INSERT INTO task_projects (scope_id, task_id, project_id)
             VALUES ('{foreign_scope}', '{foreign_task}', '{foreign_project}')"
        ))
        .await;

        let mut projects = store
            .board_project_ids(&TaskFilter {
                done: DoneFilter::Unseen { since: T0 },
                ..TaskFilter::default()
            })
            .await
            .unwrap();
        projects.sort();
        let mut expected = vec![home, participating];
        expected.sort();
        assert_eq!(projects, expected);
        assert!(!projects.contains(&foreign_project.into()));
    }
);
