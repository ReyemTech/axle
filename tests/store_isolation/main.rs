//! Scope isolation on PostgreSQL, one module per store area: scope A holds rows written with
//! the natural keys scope B then reuses; from B every read is empty or `None`, every guarded
//! write on A's ids applies nothing, and A is unchanged afterwards. Both stores run as
//! `axl_test_app`, a role row-level security applies to (`pg_scope_matrix!`).
#![cfg(feature = "pg-tests")]

use crate::common;

mod agents;
mod archive;
mod auth;
mod autonomy;
mod branch_hunks;
mod delegations;
mod delivery;
mod done_ack;
mod engine;
mod events;
mod forge;
mod github;
mod handoffs;
mod hosts;
mod knowledge;
mod limits;
mod links;
mod messages;
mod metrics;
mod needs_you;
mod offboard;
mod projects;
mod references;
mod reservations;
mod review_jobs;
mod settings;
mod signals;
mod tasks;
mod untracked;
mod usage;
mod wake;
mod wake_queue;
mod webhooks;
mod workspace;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{
    Actor, Address, Eligibility, EnrollmentId, EnrollmentKind, Importance, MessageId, ProjectId,
    SessionId, Task, TaskEvent, TaskEventKind, TaskStatus, TokenId,
};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::messages::{MessageService, NewMessage};
use axle::service::tasks::{Caller, ClaimOutcome, NewTask, TaskService};
use axle::store::{LeaseUpdate, NewEnrollment, Store, TransitionRequest};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

pub const T0: OffsetDateTime = datetime!(2026-11-27 9:00 UTC);
pub const PROJECT: &str = "github.com/acme/isolated";
pub const HOST: &str = "mac";
pub const HARNESS: &str = "claude-code";

/// What scope A holds before each test: a token, a pending enrollment, a project with two
/// agents (`me` and `peer`, one session each), a task `me` claimed, and a message from
/// `peer` to `me`.
#[allow(dead_code)] // Part of the fixture's shape even where no test reads it.
pub struct World {
    pub a: Arc<dyn Store>,
    pub b: Arc<dyn Store>,
    pub clock: Arc<TestClock>,
    pub tasks: TaskService,
    pub msgs: MessageService,
    pub token: TokenId,
    pub token_hash: String,
    pub enrollment: EnrollmentId,
    pub me: Resolved,
    pub peer: Resolved,
    pub task: Task,
    pub message: MessageId,
}

impl World {
    pub async fn new(a: Arc<dyn Store>, b: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let tasks = TaskService::new(
            a.clone(),
            clock.clone(),
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        );
        let msgs = MessageService::new(a.clone(), clock.clone());
        let token = TokenId::new();
        let token_hash = format!("hash-{token}");
        a.insert_token(token, "a", &token_hash, T0).await.unwrap();
        let enrollment = EnrollmentId::new();
        a.insert_enrollment(&NewEnrollment {
            id: enrollment,
            kind: EnrollmentKind::Code,
            purpose: axle::domain::EnrollmentPurpose::Agent,
            secret_hash: "hash-enroll",
            user_code_hash: None,
            label: "laptop",
            host: HOST,
            requester_ip: None,
            now: T0,
            expires_at: T0 + Duration::hours(1),
        })
        .await
        .unwrap();
        let me = resolve(&a, &clock, HOST, token).await;
        let peer = resolve(&a, &clock, "peer-host", token).await;
        let task = tasks
            .create(
                Caller::Agent(&me),
                NewTask {
                    project_id: project_of(&me),
                    title: "isolated work".into(),
                    eligibility: Eligibility::default(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        let task = match tasks.claim(&me, task.id).await.unwrap() {
            ClaimOutcome::Claimed(t) => t,
            other => panic!("claim: {other:?}"),
        };
        let message = msgs
            .send(
                &actor(&peer),
                NewMessage {
                    to: Address::Agent(me.agent.id),
                    subject: Some("hello".into()),
                    body: "isolated mail".into(),
                    importance: Importance::High,
                    reply_to: None,
                },
            )
            .await
            .unwrap()
            .id;
        Self {
            a,
            b,
            clock,
            tasks,
            msgs,
            token,
            token_hash,
            enrollment,
            me,
            peer,
            task,
            message,
        }
    }

    pub fn project(&self) -> ProjectId {
        project_of(&self.me)
    }

    /// A's task as A sees it now.
    pub async fn task_in_a(&self) -> Task {
        self.a
            .get_task(self.task.id)
            .await
            .unwrap()
            .expect("A's task")
    }

    /// A session of B's own, with the same project key, host and harness as `me` in A.
    pub async fn b_session(&self) -> Resolved {
        let token = TokenId::new();
        self.b
            .insert_token(token, "b", &format!("hash-{token}"), T0)
            .await
            .unwrap();
        resolve(&self.b, &self.clock, HOST, token).await
    }

    /// An event on A's task by `me`.
    pub fn event(&self, kind: TaskEventKind) -> TaskEvent {
        TaskEvent {
            id: uuid::Uuid::now_v7(),
            task_id: self.task.id,
            at: T0,
            actor: actor(&self.me),
            kind,
            note: None,
            payload: None,
        }
    }

    /// Any status of A's task to done, as `me`.
    pub fn finish(&self) -> TransitionRequest {
        TransitionRequest {
            end_live_run: false,
            task: self.task.id,
            from: vec![
                TaskStatus::Open,
                TaskStatus::Planning,
                TaskStatus::Claimed,
                TaskStatus::Blocked,
                TaskStatus::Review,
                TaskStatus::Delivering,
            ],
            to: Some(TaskStatus::Done),
            owner: None,
            lease: LeaseUpdate::Clear,
            clear_owner: true,
            now: T0,
            token: Some(self.token),
            event: self.event(TaskEventKind::Done),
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
        }
    }

    /// A's task is as it was seeded.
    pub async fn assert_task_unchanged(&self) {
        let now = self.task_in_a().await;
        assert_eq!(now.status, self.task.status, "A's task status");
        assert_eq!(now.title, self.task.title, "A's task title");
        assert_eq!(
            now.owner_session_id, self.task.owner_session_id,
            "A's task owner"
        );
    }
}

pub async fn resolve(
    store: &Arc<dyn Store>,
    clock: &Arc<TestClock>,
    host: &str,
    token: TokenId,
) -> Resolved {
    IdentityService::resolve(
        &**store,
        &**clock,
        IdentityInput {
            project_key: Some(PROJECT.into()),
            folder: None,
            host: host.into(),
            harness: HARNESS.into(),
            session: SessionId::new(),
            token,
        },
    )
    .await
    .unwrap()
}

pub fn actor(r: &Resolved) -> Actor {
    Actor::Agent(r.agent.id, r.session.id)
}

pub fn project_of(r: &Resolved) -> ProjectId {
    r.project.as_ref().expect("has a project").id
}
