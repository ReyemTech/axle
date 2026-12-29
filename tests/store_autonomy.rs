//! Autonomy's store reads: progress and re-arm marks, the open-task rule, and session
//! billing.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{
    Actor, Address, Adoption, Billing, Eligibility, Importance, Message, MessageId, MessageKind,
    PlanState, ProjectId, SessionId, Task, TaskEvent, TaskEventKind, TaskId, TaskStatus, TurnState,
    WakeAttempt, WakeChannel, WakeKind, WakeOutcome, WakeTrigger,
};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::store::{
    AttemptQuery, AutonomyMarks, NewUsage, Priced, Pricer, Reservation, Store, TaskInsert,
    TaskWakes, UsageBatch, UsageCounts,
};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-01 9:00 UTC);
const PROJECT: &str = "github.com/reyemtech/axle";

async fn agent_in(store: &Arc<dyn Store>, project: &str, host: &str) -> Resolved {
    let token = common::token(&**store).await;
    agent_at(store, project, host, None, token).await
}

async fn agent_at(
    store: &Arc<dyn Store>,
    project: &str,
    host: &str,
    folder: Option<&str>,
    token: axle::domain::TokenId,
) -> Resolved {
    IdentityService::resolve(
        &**store,
        &TestClock::new(T0 - Duration::minutes(30)),
        IdentityInput {
            project_key: Some(project.into()),
            host: host.into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token,
            folder: folder.map(str::to_string),
        },
    )
    .await
    .unwrap()
}

fn task_in(project: ProjectId, title: &str, at: OffsetDateTime) -> Task {
    Task {
        id: TaskId::new(),
        project_id: project,
        parent_id: None,
        title: title.into(),
        body: String::new(),
        status: TaskStatus::Open,
        owner_session_id: None,
        owner_agent_id: None,
        lease_expires_at: None,
        lease_epoch: 0,
        lease_ttl: None,
        eligibility: Eligibility::default(),
        created_by: Actor::Human,
        created_at: at,
        updated_at: at,
        done_at: None,
        acked_at: None,
        version: 0,
        expected_prs: None,
        requires_plan: false,
        plan_state: PlanState::None,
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
        delivery_stage: None,
        block: None,
    }
}

async fn insert(store: &Arc<dyn Store>, task: &Task) {
    let event = TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: task.id,
        at: task.created_at,
        actor: task.created_by,
        kind: TaskEventKind::Created,
        note: None,
        payload: None,
    };
    let first = message(task, Actor::Human, MessageKind::Message, task.created_at);
    assert!(matches!(
        store
            .insert_task(task, &[], None, None, &event, &first, &[])
            .await
            .unwrap(),
        TaskInsert::Inserted { .. }
    ));
}

fn message(task: &Task, from: Actor, kind: MessageKind, at: OffsetDateTime) -> Message {
    Message {
        id: MessageId::new(),
        project_id: Some(task.project_id),
        from,
        to: Address::Task(task.id),
        subject: None,
        body: "a post".into(),
        importance: Importance::Normal,
        task_id: Some(task.id),
        reply_to: None,
        created_at: at,
        kind,
        options: Vec::new(),
    }
}

async fn event(
    store: &Arc<dyn Store>,
    task: TaskId,
    actor: Actor,
    kind: TaskEventKind,
    at: OffsetDateTime,
) {
    store
        .append_task_event(&TaskEvent {
            id: uuid::Uuid::now_v7(),
            task_id: task,
            at,
            actor,
            kind,
            note: None,
            payload: None,
        })
        .await
        .unwrap();
}

fn by(a: &Resolved) -> Actor {
    Actor::Agent(a.agent.id, a.session.id)
}

// ---------------------------------------------------------------- marks

store_matrix!(
    autonomy_marks_progress,
    |store: Arc<dyn Store>| async move {
        let owner = agent_in(&store, PROJECT, "a").await;
        let other = agent_in(&store, PROJECT, "b").await;
        let project = owner.project.as_ref().unwrap().id;
        let task = task_in(project, "work", T0);
        insert(&store, &task).await;

        // Nothing yet: the human's creation post re-arms, but nothing is progress.
        let marks = store.autonomy_marks(task.id, owner.agent.id).await.unwrap();
        assert_eq!(marks.progress_at, None);

        // The owner's lease keep-alive and workspace are not progress; another agent's edit
        // is not either.
        event(
            &store,
            task.id,
            by(&owner),
            TaskEventKind::Renewed,
            T0 + Duration::minutes(1),
        )
        .await;
        event(
            &store,
            task.id,
            by(&owner),
            TaskEventKind::Workspace,
            T0 + Duration::minutes(2),
        )
        .await;
        event(
            &store,
            task.id,
            by(&other),
            TaskEventKind::Edited,
            T0 + Duration::minutes(3),
        )
        .await;
        // Axle's own notes (no agent) are not progress.
        event(
            &store,
            task.id,
            Actor::Human,
            TaskEventKind::AutonomyNudged,
            T0 + Duration::minutes(4),
        )
        .await;
        let marks = store.autonomy_marks(task.id, owner.agent.id).await.unwrap();
        assert_eq!(marks.progress_at, None);

        // The owner declaring paths is.
        let declared = T0 + Duration::minutes(5);
        event(
            &store,
            task.id,
            by(&owner),
            TaskEventKind::PathsDeclared,
            declared,
        )
        .await;
        let marks = store.autonomy_marks(task.id, owner.agent.id).await.unwrap();
        assert_eq!(marks.progress_at, Some(declared));

        // So is the PR moving, whoever records it (Axle's `pr_paths` on a push).
        let pushed = T0 + Duration::minutes(6);
        event(
            &store,
            task.id,
            Actor::Human,
            TaskEventKind::PrPaths,
            pushed,
        )
        .await;
        let marks = store.autonomy_marks(task.id, owner.agent.id).await.unwrap();
        assert_eq!(marks.progress_at, Some(pushed));

        // A thread post by the owner is talk, not progress.
        store
            .insert_message(
                &message(
                    &task,
                    by(&owner),
                    MessageKind::Message,
                    T0 + Duration::minutes(7),
                ),
                None,
            )
            .await
            .unwrap();
        let marks = store.autonomy_marks(task.id, owner.agent.id).await.unwrap();
        assert_eq!(marks.progress_at, Some(pushed));

        // Another task's events never count.
        let elsewhere = task_in(project, "other", T0);
        insert(&store, &elsewhere).await;
        let marks = store
            .autonomy_marks(elsewhere.id, owner.agent.id)
            .await
            .unwrap();
        assert_eq!(marks.progress_at, None);
    }
);

store_matrix!(autonomy_marks_rearm, |store: Arc<dyn Store>| async move {
    let owner = agent_in(&store, PROJECT, "a").await;
    let project = owner.project.as_ref().unwrap().id;
    let task = task_in(project, "work", T0);
    insert(&store, &task).await;
    // The creation post is the human's.
    let marks = store.autonomy_marks(task.id, owner.agent.id).await.unwrap();
    assert_eq!(marks.rearm_at, Some(T0));

    let claimed = T0 + Duration::minutes(1);
    event(&store, task.id, by(&owner), TaskEventKind::Claimed, claimed).await;
    assert_eq!(
        store.autonomy_marks(task.id, owner.agent.id).await.unwrap(),
        AutonomyMarks {
            progress_at: Some(claimed),
            rearm_at: Some(claimed),
        }
    );

    // Axle's own `system` note and the owner's post do not re-arm.
    store
        .insert_message(
            &message(
                &task,
                Actor::Human,
                MessageKind::System,
                T0 + Duration::minutes(2),
            ),
            None,
        )
        .await
        .unwrap();
    store
        .insert_message(
            &message(
                &task,
                by(&owner),
                MessageKind::Message,
                T0 + Duration::minutes(3),
            ),
            None,
        )
        .await
        .unwrap();
    let marks = store.autonomy_marks(task.id, owner.agent.id).await.unwrap();
    assert_eq!(marks.rearm_at, Some(claimed));

    // A human post does.
    let posted = T0 + Duration::minutes(4);
    store
        .insert_message(
            &message(&task, Actor::Human, MessageKind::Message, posted),
            None,
        )
        .await
        .unwrap();
    let marks = store.autonomy_marks(task.id, owner.agent.id).await.unwrap();
    assert_eq!(marks.rearm_at, Some(posted));

    // So do an unblock and a plan decision (Axle's or the human's).
    let unblocked = T0 + Duration::minutes(5);
    event(
        &store,
        task.id,
        Actor::Human,
        TaskEventKind::Unblocked,
        unblocked,
    )
    .await;
    assert_eq!(
        store
            .autonomy_marks(task.id, owner.agent.id)
            .await
            .unwrap()
            .rearm_at,
        Some(unblocked)
    );
    let approved = T0 + Duration::minutes(6);
    event(
        &store,
        task.id,
        Actor::Human,
        TaskEventKind::PlanApproved,
        approved,
    )
    .await;
    assert_eq!(
        store
            .autonomy_marks(task.id, owner.agent.id)
            .await
            .unwrap()
            .rearm_at,
        Some(approved)
    );
    // A nudge note does not.
    event(
        &store,
        task.id,
        Actor::Human,
        TaskEventKind::AutonomyNudged,
        T0 + Duration::minutes(7),
    )
    .await;
    assert_eq!(
        store
            .autonomy_marks(task.id, owner.agent.id)
            .await
            .unwrap()
            .rearm_at,
        Some(approved)
    );
});

// ---------------------------------------------------------------- open tasks

store_matrix!(
    autonomy_open_tasks_rule,
    |store: Arc<dyn Store>| async move {
        let a = agent_in(&store, PROJECT, "a").await;
        let b = agent_in(&store, PROJECT, "b").await;
        let project = a.project.as_ref().unwrap().id;
        let now = T0 + Duration::hours(1);
        let at = |m: i64| T0 + Duration::minutes(m);

        // Created out of order: the read sorts by `created_at`.
        let newer = task_in(project, "newer open", at(5));
        insert(&store, &newer).await;
        let oldest = task_in(project, "oldest open", at(1));
        insert(&store, &oldest).await;

        // Excluded: sanctioned (the wake queue's), requested, a request (depth 1), a live claim.
        let mut sanctioned = task_in(project, "sanctioned", at(0));
        sanctioned.sanctioned = true;
        insert(&store, &sanctioned).await;
        let mut requested = task_in(project, "requested", at(0));
        requested.status = TaskStatus::Requested;
        insert(&store, &requested).await;
        let mut request = task_in(project, "a request", at(0));
        request.request_depth = 1;
        insert(&store, &request).await;
        let mut live = task_in(project, "live claim", at(0));
        live.status = TaskStatus::Claimed;
        live.owner_session_id = Some(b.session.id);
        live.owner_agent_id = Some(b.agent.id);
        live.lease_expires_at = Some(now + Duration::minutes(10));
        insert(&store, &live).await;

        // Included: a lapsed claim and a lapsed planning claim.
        let mut lapsed = task_in(project, "lapsed claim", at(3));
        lapsed.status = TaskStatus::Claimed;
        lapsed.owner_session_id = Some(b.session.id);
        lapsed.owner_agent_id = Some(b.agent.id);
        lapsed.lease_expires_at = Some(now);
        insert(&store, &lapsed).await;

        // A parent with an open child is skipped; the child itself is a candidate. A parent whose
        // children are all done or cancelled is a candidate.
        let parent = task_in(project, "parent", at(0));
        insert(&store, &parent).await;
        let mut child = task_in(project, "child", at(4));
        child.parent_id = Some(parent.id);
        insert(&store, &child).await;
        let finished = task_in(project, "finished parent", at(2));
        insert(&store, &finished).await;
        let mut done_child = task_in(project, "done child", at(0));
        done_child.parent_id = Some(finished.id);
        done_child.status = TaskStatus::Done;
        done_child.done_at = Some(at(0));
        insert(&store, &done_child).await;

        // Another project's open task never shows.
        let elsewhere = agent_in(&store, "github.com/reyemtech/other", "a").await;
        insert(
            &store,
            &task_in(elsewhere.project.as_ref().unwrap().id, "elsewhere", at(0)),
        )
        .await;

        let ids = |tasks: Vec<Task>| tasks.into_iter().map(|t| t.title).collect::<Vec<_>>();
        assert_eq!(
            ids(store.autonomy_open_tasks(project, now, 50).await.unwrap()),
            // "child" first: its open parent waits on it (an unblocker in the pick order).
            vec![
                "child",
                "oldest open",
                "finished parent",
                "lapsed claim",
                "newer open"
            ]
        );
        assert_eq!(
            ids(store.autonomy_open_tasks(project, now, 2).await.unwrap()),
            vec!["child", "oldest open"]
        );

        // A task a session is reserved for is skipped until the reservation lapses.
        store
            .report_turn(
                a.session.id,
                Some(TurnState::Idle),
                Some(WakeChannel::ClaudeSocket),
                now - Duration::minutes(1),
            )
            .await
            .unwrap();
        store.touch_heartbeat(a.session.id, now).await.unwrap();
        assert!(
            store
                .reserve_session(&Reservation {
                    session: a.session.id,
                    task: Some(oldest.id),
                    now,
                    until: now + Duration::minutes(2),
                    live_since: now - Duration::seconds(90),
                    idle_before: now - Duration::seconds(5),
                    new_job: false,
                    claim_cap: 1,
                    allow_unsanctioned: false,
                })
                .await
                .unwrap()
        );
        let open = ids(store.autonomy_open_tasks(project, now, 50).await.unwrap());
        assert!(!open.contains(&"oldest open".to_string()), "{open:?}");
        let later = ids(store
            .autonomy_open_tasks(project, now + Duration::minutes(2), 50)
            .await
            .unwrap());
        assert_eq!(later.get(1).map(String::as_str), Some("oldest open"));
    }
);

store_matrix!(autonomy_open_tasks_folded_project, |store: Arc<
    dyn Store,
>| async move {
    // The git project exists (another machine works in it); this machine's local project
    // for the same folder is then adopted into it, so its id becomes a redirect.
    let git = agent_in(&store, "github.com/acme/web", "Studio").await;
    let git_id = git.project.as_ref().unwrap().id;
    let token = common::token(&*store).await;
    let local = agent_at(
        &store,
        "local/Mac/web",
        "Mac",
        Some("0123456789abcdef"),
        token,
    )
    .await;
    let local_id = local.project.as_ref().unwrap().id;
    insert(&store, &task_in(local_id, "from the local project", T0)).await;
    insert(
        &store,
        &task_in(git_id, "from the git project", T0 + Duration::minutes(1)),
    )
    .await;
    store
        .note_adoption(local_id, "github.com/acme/web")
        .await
        .unwrap();
    match store.adopt_project(local_id, "web", T0).await.unwrap() {
        Adoption::Merged(p) => assert_eq!(p.id, git_id),
        Adoption::Renamed(p) => panic!("expected a merge, got a rename of {}", p.key),
    }
    let titles = |tasks: Vec<Task>| tasks.into_iter().map(|t| t.title).collect::<Vec<_>>();
    let via_old = titles(store.autonomy_open_tasks(local_id, T0, 50).await.unwrap());
    let via_new = titles(store.autonomy_open_tasks(git_id, T0, 50).await.unwrap());
    assert_eq!(via_old, via_new);
    assert_eq!(
        via_new,
        vec!["from the local project", "from the git project"]
    );
    // The batched read resolves a folded id the same way, keyed by the id asked for.
    let many = store
        .autonomy_open_tasks_many(&[local_id, git_id], T0, 50)
        .await
        .unwrap();
    for asked in [local_id, git_id] {
        let titles: Vec<String> = many
            .iter()
            .filter(|(p, _)| *p == asked)
            .map(|(_, t)| t.title.clone())
            .collect();
        assert_eq!(titles, via_new, "{asked}");
    }
});

// ---------------------------------------------------------------- billing

struct NoPrice;

impl Pricer for NoPrice {
    fn price(&self, _model: &str, _speed: Option<&str>, _counts: &UsageCounts) -> Option<Priced> {
        None
    }
}

async fn usage(
    store: &Arc<dyn Store>,
    a: &Resolved,
    key: &str,
    billing: Billing,
    at: OffsetDateTime,
) {
    let records = [NewUsage {
        key: key.into(),
        model: "m".into(),
        counts: UsageCounts {
            input: 1,
            ..UsageCounts::default()
        },
        speed: None,
        billing,
        occurred_at: at,
        task: None,
    }];
    store
        .insert_usage(
            &UsageBatch {
                session: a.session.id,
                agent: &a.agent,
                token: common::token(&**store).await,
                parser: "test/1",
                harness_session_id: None,
                records: &records,
                now: at,
            },
            &NoPrice,
        )
        .await
        .unwrap();
}

store_matrix!(
    session_billing_newest_record,
    |store: Arc<dyn Store>| async move {
        let a = agent_in(&store, PROJECT, "a").await;
        let b = agent_in(&store, PROJECT, "b").await;
        let none = agent_in(&store, PROJECT, "c").await;
        // `a` switched from an API key to a subscription; the record that happened last wins,
        // whatever order they were reported in.
        usage(
            &store,
            &a,
            "a2",
            Billing::Subscription,
            T0 + Duration::minutes(2),
        )
        .await;
        usage(&store, &a, "a1", Billing::Api, T0 + Duration::minutes(1)).await;
        usage(&store, &b, "b1", Billing::Api, T0).await;
        let got = store
            .session_billing(&[a.session.id, none.session.id, b.session.id])
            .await
            .unwrap();
        assert_eq!(
            got,
            vec![
                (a.session.id, Billing::Subscription),
                (b.session.id, Billing::Api)
            ]
        );
        assert!(store.session_billing(&[]).await.unwrap().is_empty());
    }
);

store_matrix!(
    project_wake_attempts_filters_before_the_limit,
    |store: Arc<dyn Store>| async move {
        use axle::domain::{WakeAttempt, WakeKind, WakeOutcome, WakeTrigger};
        let a = agent_in(&store, PROJECT, "a").await;
        let b = agent_in(&store, "github.com/acme/other", "b").await;
        let pa = a.project.as_ref().unwrap().id;
        let pb = b.project.as_ref().unwrap().id;
        let mine = task_in(pa, "mine", T0);
        let theirs = task_in(pb, "theirs", T0);
        insert(&store, &mine).await;
        insert(&store, &theirs).await;
        let wake = |task: TaskId, trigger, outcome, at| WakeAttempt {
            id: uuid::Uuid::now_v7(),
            kind: WakeKind::Wake,
            trigger,
            task_id: Some(task),
            session_id: Some(a.session.id),
            from_agent_id: None,
            runner_id: None,
            run_id: None,
            outcome,
            detail: None,
            pr_url: None,
            at,
        };
        let triggers = [WakeTrigger::AutonomyResume, WakeTrigger::AutonomyPickup];
        // Oldest first: two of this project's (one not autonomous, one not sent), then
        // the autonomous one, then many newer ones of the other project.
        for w in [
            wake(mine.id, WakeTrigger::HumanPost, WakeOutcome::Sent, T0),
            wake(
                mine.id,
                WakeTrigger::AutonomyResume,
                WakeOutcome::Skipped,
                T0,
            ),
            wake(
                mine.id,
                WakeTrigger::AutonomyPickup,
                WakeOutcome::Sent,
                T0 + Duration::seconds(1),
            ),
        ] {
            store.insert_wake_attempt(&w).await.unwrap();
        }
        for i in 0..30 {
            store
                .insert_wake_attempt(&wake(
                    theirs.id,
                    WakeTrigger::AutonomyResume,
                    WakeOutcome::Sent,
                    T0 + Duration::seconds(10 + i),
                ))
                .await
                .unwrap();
        }
        let got = store.project_wake_attempts(pa, &triggers, 5).await.unwrap();
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].task_id, Some(mine.id));
        assert_eq!(got[0].trigger, WakeTrigger::AutonomyPickup);
        let got = store.project_wake_attempts(pb, &triggers, 5).await.unwrap();
        assert_eq!(got.len(), 5);
        assert!(got.windows(2).all(|w| w[0].at >= w[1].at), "newest first");
    }
);

// ---------------------------------------------------------------- batched reads

store_matrix!(autonomy_marks_many_matches_marks, |store: Arc<
    dyn Store,
>| async move {
    let owner = agent_in(&store, PROJECT, "a").await;
    let other = agent_in(&store, PROJECT, "b").await;
    let project = owner.project.as_ref().unwrap().id;
    let at = |m: i64| T0 + Duration::minutes(m);
    let quiet = task_in(project, "quiet", at(0));
    insert(&store, &quiet).await;
    let busy = task_in(project, "busy", at(0));
    insert(&store, &busy).await;
    let posted = task_in(project, "posted", at(0));
    insert(&store, &posted).await;
    // Progress by the owner, talk and a claim by the other agent, a human post after
    // the re-arm event on one task and before it on another.
    event(
        &store,
        busy.id,
        by(&owner),
        TaskEventKind::PathsDeclared,
        at(3),
    )
    .await;
    event(&store, busy.id, by(&other), TaskEventKind::Claimed, at(5)).await;
    event(
        &store,
        posted.id,
        Actor::Human,
        TaskEventKind::Unblocked,
        at(2),
    )
    .await;
    store
        .insert_message(
            &message(&posted, Actor::Human, MessageKind::Message, at(4)),
            None,
        )
        .await
        .unwrap();
    store
        .insert_message(
            &message(&busy, Actor::Human, MessageKind::Message, at(1)),
            None,
        )
        .await
        .unwrap();

    assert!(store.autonomy_marks_many(&[]).await.unwrap().is_empty());
    let pairs = [
        (quiet.id, owner.agent.id),
        (busy.id, owner.agent.id),
        (busy.id, other.agent.id),
        (posted.id, owner.agent.id),
        (TaskId::new(), owner.agent.id),
    ];
    let many = store.autonomy_marks_many(&pairs).await.unwrap();
    assert_eq!(many.len(), pairs.len());
    for (i, (task, agent)) in pairs.iter().enumerate() {
        let one = store.autonomy_marks(*task, *agent).await.unwrap();
        // The pairs repeat a task, so match by position among that task's rows.
        let nth = pairs[..i].iter().filter(|(t, _)| t == task).count();
        let row = many
            .iter()
            .filter(|(t, _)| t == task)
            .nth(nth)
            .unwrap_or_else(|| panic!("a row for pair {i}"));
        if *task == busy.id {
            // Both pairs of `busy` share the re-arm mark; progress differs by owner.
            assert_eq!(row.1.rearm_at, one.rearm_at, "pair {i}");
            let progress: Vec<_> = many
                .iter()
                .filter(|(t, _)| t == task)
                .map(|(_, m)| m.progress_at)
                .collect();
            assert!(progress.contains(&one.progress_at), "pair {i}");
        } else {
            assert_eq!(row.1, one, "pair {i}");
        }
    }
    // The values themselves, not only agreement.
    let marks = store
        .autonomy_marks(posted.id, owner.agent.id)
        .await
        .unwrap();
    assert_eq!(marks.rearm_at, Some(at(4)));
    let marks = store.autonomy_marks(busy.id, owner.agent.id).await.unwrap();
    assert_eq!(marks.rearm_at, Some(at(5)));
    assert_eq!(marks.progress_at, Some(at(3)));
});

async fn wake(
    store: &Arc<dyn Store>,
    task: TaskId,
    trigger: WakeTrigger,
    kind: WakeKind,
    outcome: WakeOutcome,
    at: OffsetDateTime,
) {
    store
        .insert_wake_attempt(&WakeAttempt {
            id: uuid::Uuid::now_v7(),
            kind,
            trigger,
            task_id: Some(task),
            session_id: None,
            from_agent_id: None,
            runner_id: None,
            run_id: None,
            outcome,
            detail: None,
            pr_url: None,
            at,
        })
        .await
        .unwrap();
}

store_matrix!(
    autonomy_wake_counts_by_task,
    |store: Arc<dyn Store>| async move {
        let a = agent_in(&store, PROJECT, "a").await;
        let project = a.project.as_ref().unwrap().id;
        let at = |m: i64| T0 + Duration::minutes(m);
        let one = task_in(project, "one", at(0));
        insert(&store, &one).await;
        let two = task_in(project, "two", at(0));
        insert(&store, &two).await;
        let none = task_in(project, "none", at(0));
        insert(&store, &none).await;
        use WakeKind::Wake;
        use WakeOutcome::Sent;
        use WakeTrigger::{AutonomyChain, AutonomyPickup, AutonomyResume};
        wake(&store, one.id, AutonomyResume, Wake, Sent, at(1)).await;
        wake(&store, one.id, AutonomyResume, Wake, Sent, at(3)).await;
        wake(&store, one.id, AutonomyPickup, Wake, Sent, at(4)).await;
        // Not counted: not sent, or not a wake.
        wake(
            &store,
            one.id,
            AutonomyResume,
            Wake,
            WakeOutcome::Failed,
            at(5),
        )
        .await;
        wake(
            &store,
            one.id,
            AutonomyResume,
            WakeKind::Headless,
            Sent,
            at(6),
        )
        .await;
        wake(&store, two.id, AutonomyChain, Wake, Sent, at(2)).await;

        let q = |task: TaskId, since: i64| (task, at(since));
        let mut all = store
            .autonomy_wake_counts(&[q(one.id, 0), q(two.id, 0), q(none.id, 0)], None)
            .await
            .unwrap();
        all.sort_by_key(|w| w.sent);
        assert_eq!(
            all,
            vec![
                TaskWakes {
                    task: two.id,
                    sent: 1,
                    last: at(2)
                },
                TaskWakes {
                    task: one.id,
                    sent: 3,
                    last: at(4)
                },
            ]
        );
        // Each task's own `since` (inclusive), and the trigger filter.
        let resume = store
            .autonomy_wake_counts(&[q(one.id, 3), q(two.id, 0)], Some(&[AutonomyResume]))
            .await
            .unwrap();
        assert_eq!(
            resume,
            vec![TaskWakes {
                task: one.id,
                sent: 1,
                last: at(3)
            }]
        );
        let picked = store
            .autonomy_wake_counts(
                &[q(one.id, 0), q(two.id, 0)],
                Some(&[AutonomyPickup, AutonomyChain]),
            )
            .await
            .unwrap();
        assert_eq!(picked.len(), 2);
        // The same as `count_wake_attempts` for each.
        for w in &picked {
            let n = store
                .count_wake_attempts(&AttemptQuery {
                    kind: Wake,
                    outcome: Sent,
                    session: None,
                    task: Some(w.task),
                    from_agent: None,
                    triggers: Some(vec![AutonomyPickup, AutonomyChain]),
                    since: at(0),
                    per_prompt: false,
                })
                .await
                .unwrap();
            assert_eq!(w.sent, n);
        }
        assert!(
            store
                .autonomy_wake_counts(&[q(one.id, 0)], Some(&[]))
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .autonomy_wake_counts(&[], None)
                .await
                .unwrap()
                .is_empty()
        );
    }
);

store_matrix!(
    autonomy_reopened_at_newest,
    |store: Arc<dyn Store>| async move {
        let a = agent_in(&store, PROJECT, "a").await;
        let project = a.project.as_ref().unwrap().id;
        let at = |m: i64| T0 + Duration::minutes(m);
        let back = task_in(project, "back", at(0));
        insert(&store, &back).await;
        let fresh = task_in(project, "fresh", at(0));
        insert(&store, &fresh).await;
        event(&store, back.id, by(&a), TaskEventKind::Released, at(1)).await;
        event(
            &store,
            back.id,
            Actor::Human,
            TaskEventKind::Reopened,
            at(3),
        )
        .await;
        // Not a reopening: a claim and an edit.
        event(&store, back.id, by(&a), TaskEventKind::Claimed, at(4)).await;
        event(&store, fresh.id, by(&a), TaskEventKind::Edited, at(2)).await;
        let rows = store
            .autonomy_reopened_at(&[back.id, fresh.id])
            .await
            .unwrap();
        assert_eq!(rows, vec![(back.id, at(3))]);
        assert!(store.autonomy_reopened_at(&[]).await.unwrap().is_empty());
    }
);

store_matrix!(autonomy_open_tasks_many_matches_single, |store: Arc<
    dyn Store,
>| async move {
    let a = agent_in(&store, PROJECT, "a").await;
    let b = agent_in(&store, "github.com/reyemtech/other", "a").await;
    let empty = agent_in(&store, "github.com/reyemtech/empty", "a").await;
    let (pa, pb, pe) = (
        a.project.as_ref().unwrap().id,
        b.project.as_ref().unwrap().id,
        empty.project.as_ref().unwrap().id,
    );
    let now = T0 + Duration::hours(1);
    let at = |m: i64| T0 + Duration::minutes(m);
    for (p, n) in [(pa, 4), (pb, 3)] {
        for i in 0..n {
            let mut t = task_in(p, &format!("{i}"), at(10 - i));
            if i == 1 {
                t.priority = axle::domain::Priority::Urgent;
            }
            insert(&store, &t).await;
        }
    }
    let mut sanctioned = task_in(pa, "sanctioned", at(0));
    sanctioned.sanctioned = true;
    insert(&store, &sanctioned).await;

    assert!(
        store
            .autonomy_open_tasks_many(&[], now, 50)
            .await
            .unwrap()
            .is_empty()
    );
    for limit in [50, 2] {
        let many = store
            .autonomy_open_tasks_many(&[pa, pb, pe], now, limit)
            .await
            .unwrap();
        for p in [pa, pb, pe] {
            let single: Vec<TaskId> = store
                .autonomy_open_tasks(p, now, limit)
                .await
                .unwrap()
                .into_iter()
                .map(|t| t.id)
                .collect();
            let batched: Vec<TaskId> = many
                .iter()
                .filter(|(asked, _)| *asked == p)
                .map(|(_, t)| t.id)
                .collect();
            assert_eq!(batched, single, "project {p}, limit {limit}");
        }
    }
});

// The published status snapshot: one row per scope, round-tripped as stored, and never
// replaced by a snapshot computed earlier than the stored one.
store_matrix!(
    autonomy_snapshot_round_trip,
    |store: Arc<dyn Store>| async move {
        use axle::store::AutonomySnapshotRow;
        assert_eq!(store.autonomy_snapshot().await.unwrap(), None);
        let first = AutonomySnapshotRow {
            computed_at: T0,
            payload: r#"{"a":1}"#.into(),
        };
        assert!(store.put_autonomy_snapshot(&first).await.unwrap());
        assert_eq!(
            store.autonomy_snapshot().await.unwrap(),
            Some(first.clone())
        );
        let later = AutonomySnapshotRow {
            computed_at: T0 + Duration::seconds(30),
            payload: r#"{"a":2}"#.into(),
        };
        assert!(store.put_autonomy_snapshot(&later).await.unwrap());
        assert_eq!(
            store.autonomy_snapshot().await.unwrap(),
            Some(later.clone())
        );
        // A slower computation that began before `later` finishes last: it is not stored.
        let older = AutonomySnapshotRow {
            computed_at: T0 + Duration::seconds(10),
            payload: r#"{"a":3}"#.into(),
        };
        assert!(!store.put_autonomy_snapshot(&older).await.unwrap());
        assert_eq!(store.autonomy_snapshot().await.unwrap(), Some(later));
    }
);

store_matrix!(
    autonomy_unblocks_counts_waiters,
    |store: Arc<dyn Store>| async move {
        let a = agent_in(&store, PROJECT, "a").await;
        let p = a.project.as_ref().unwrap().id;
        let at = |m: i64| T0 + Duration::minutes(m);
        let blocker = task_in(p, "blocker", at(0));
        let lonely = task_in(p, "nobody waits", at(1));
        insert(&store, &blocker).await;
        insert(&store, &lonely).await;
        // Two open tasks and a done one wait on `blocker`.
        let mut waiters = Vec::new();
        for (i, status) in [TaskStatus::Open, TaskStatus::Open, TaskStatus::Done]
            .into_iter()
            .enumerate()
        {
            let mut t = task_in(p, &format!("waiter {i}"), at(2 + i as i64));
            t.status = status;
            let event = TaskEvent {
                id: uuid::Uuid::now_v7(),
                task_id: t.id,
                at: t.created_at,
                actor: t.created_by,
                kind: TaskEventKind::Created,
                note: None,
                payload: None,
            };
            let first = message(&t, Actor::Human, MessageKind::Message, t.created_at);
            store
                .insert_task(
                    &t,
                    &[],
                    None,
                    None,
                    &event,
                    &first,
                    &[(blocker.id, axle::domain::DependUntil::Done)],
                )
                .await
                .unwrap();
            waiters.push(t);
        }
        // A subtask's open parent waits on it.
        let parent = task_in(p, "parent", at(10));
        insert(&store, &parent).await;
        let mut child = task_in(p, "child", at(11));
        child.parent_id = Some(parent.id);
        insert(&store, &child).await;
        let mut rows = store
            .autonomy_unblocks(&[blocker.id, lonely.id, child.id])
            .await
            .unwrap();
        rows.sort();
        let mut want = vec![(blocker.id, 2), (child.id, 1)];
        want.sort();
        assert_eq!(rows, want);
        assert!(store.autonomy_unblocks(&[]).await.unwrap().is_empty());
    }
);

// Manual rank (`Task::rank`): set and clear on open work only, and a ranked task comes before
// an unranked one within its priority, lowest rank first, compared byte by byte.
store_matrix!(
    task_rank_set_and_clear,
    |store: Arc<dyn Store>| async move {
        let a = agent_in(&store, PROJECT, "a").await;
        let project = a.project.as_ref().unwrap().id;
        let mut ranked = task_in(project, "ranked on insert", T0);
        ranked.rank = Some("k".into());
        insert(&store, &ranked).await;
        let read = |id| {
            let store = store.clone();
            async move { store.get_task(id).await.unwrap().unwrap().rank }
        };
        assert_eq!(read(ranked.id).await.as_deref(), Some("k"));

        let open = task_in(project, "open", T0);
        insert(&store, &open).await;
        assert!(
            store
                .set_task_ranks(&[(open.id, Some("V".into()))], &[], None)
                .await
                .unwrap()
        );
        assert_eq!(read(open.id).await.as_deref(), Some("V"));
        let version = store.get_task(open.id).await.unwrap().unwrap().version;
        assert!(
            store
                .set_task_ranks(&[(open.id, None)], &[], None)
                .await
                .unwrap()
        );
        let cleared = store.get_task(open.id).await.unwrap().unwrap();
        assert_eq!(cleared.rank, None);
        // An ordering preference, not task state.
        assert_eq!(cleared.version, version);

        let mut done = task_in(project, "done", T0);
        done.status = TaskStatus::Done;
        done.done_at = Some(T0);
        insert(&store, &done).await;
        assert!(
            !store
                .set_task_ranks(&[(done.id, Some("V".into()))], &[], None)
                .await
                .unwrap()
        );
        assert_eq!(read(done.id).await, None);
        assert!(
            !store
                .set_task_ranks(&[(TaskId::new(), Some("V".into()))], &[], None)
                .await
                .unwrap()
        );

        // The guard: a task whose rank changed, or that is not open, writes nothing.
        let other = task_in(project, "other", T0);
        insert(&store, &other).await;
        let w = |r: &str| vec![(other.id, Some(r.to_string()))];
        assert!(
            !store
                .set_task_ranks(&w("m"), &[(ranked.id, Some("j".into()))], None)
                .await
                .unwrap()
        );
        assert!(
            !store
                .set_task_ranks(
                    &[(open.id, Some("p".into())), (done.id, Some("q".into()))],
                    &[],
                    None,
                )
                .await
                .unwrap()
        );
        assert_eq!(read(other.id).await, None);
        assert_eq!(read(open.id).await, None, "all or nothing");
        assert!(
            !store
                .set_task_ranks(
                    &w("m"),
                    &[(ranked.id, Some("k".into())), (other.id, None)],
                    Some(axle::domain::Priority::High),
                )
                .await
                .unwrap()
        );
        assert_eq!(
            read(other.id).await,
            None,
            "the priority is part of the guard"
        );
        assert!(
            store
                .set_task_ranks(
                    &w("m"),
                    &[(ranked.id, Some("k".into())), (other.id, None)],
                    Some(axle::domain::Priority::Normal),
                )
                .await
                .unwrap()
        );
        assert_eq!(read(other.id).await.as_deref(), Some("m"));
    }
);

store_matrix!(rank_orders_open_work_within_priority, |store: Arc<
    dyn Store,
>| async move {
    let a = agent_in(&store, PROJECT, "a").await;
    let project = a.project.as_ref().unwrap().id;
    let now = T0 + Duration::hours(1);
    let at = |m: i64| T0 + Duration::minutes(m);
    // Oldest first among the unranked; "B" < "a" in byte order (a locale collation would not
    // say so).
    let unranked = task_in(project, "unranked", at(0));
    insert(&store, &unranked).await;
    let mut lower = task_in(project, "rank a", at(1));
    lower.rank = Some("a".into());
    insert(&store, &lower).await;
    let mut upper = task_in(project, "rank B", at(2));
    upper.rank = Some("B".into());
    insert(&store, &upper).await;
    let mut high = task_in(project, "high unranked", at(3));
    high.priority = axle::domain::Priority::High;
    insert(&store, &high).await;
    let want = ["high unranked", "rank B", "rank a", "unranked"];

    let titles = |tasks: Vec<Task>| tasks.into_iter().map(|t| t.title).collect::<Vec<_>>();
    assert_eq!(
        titles(store.autonomy_open_tasks(project, now, 50).await.unwrap()),
        want
    );
    let many = store
        .autonomy_open_tasks_many(&[project], now, 50)
        .await
        .unwrap();
    assert_eq!(titles(many.into_iter().map(|(_, t)| t).collect()), want);
});
