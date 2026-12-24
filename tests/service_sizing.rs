//! Task sizing and agent fit in the service layer (`service::sizing`): estimate validation
//! and revision, requirement edits, declared profiles and who may change them, the
//! requirement hard gate in the guarded claim, and advisory fit ranking with aging and
//! show-all.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{ProjectId, SessionId, Task, TaskEventKind, TaskId, TaskStatus};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::sizing::{
    FitCategory, NewEstimate, ProfileEntryInput, SizingError, SizingService, explain,
    parse_profile, parse_requirements, parse_size, rank_tasks,
};
use axle::service::tasks::{Caller, ClaimOutcome, NewTask, TaskError, TaskService};
use axle::store::{CapabilityProfile, Store, TaskSize};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-02 9:00 UTC);
const HOME: &str = "github.com/reyemtech/axle";
const OTHER: &str = "github.com/reyemtech/other";
const SECRET: &str = "SECRET-NOTE do not leak";

struct Env {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    tasks: Arc<TaskService>,
    sizing: SizingService,
}

impl Env {
    fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let tasks = Arc::new(TaskService::new(
            store.clone(),
            clock.clone(),
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        ));
        let sizing = SizingService::new(store.clone(), clock.clone());
        Self {
            store,
            clock,
            tasks,
            sizing,
        }
    }

    async fn session(&self, project: &str, host: &str) -> Resolved {
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(project.into()),
                folder: None,
                host: host.into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: common::token(&*self.store).await,
            },
        )
        .await
        .unwrap()
    }

    async fn create(
        &self,
        by: Caller<'_>,
        project: ProjectId,
        title: &str,
        estimate: NewEstimate,
    ) -> Result<Task, TaskError> {
        self.tasks
            .create(
                by,
                NewTask {
                    project_id: project,
                    title: title.into(),
                    body: "body".into(),
                    estimate,
                    ..NewTask::default()
                },
            )
            .await
    }

    async fn needs(&self, project: ProjectId, title: &str, reqs: &[&str]) -> Task {
        self.create(Caller::Human, project, title, requires(reqs))
            .await
            .unwrap()
    }

    async fn declare(&self, who: &Resolved, entries: &[(&str, &str, Option<&str>)]) {
        self.sizing
            .set_profile(Caller::Agent(who), who.agent.id, &profile_input(entries))
            .await
            .unwrap();
    }

    async fn events(&self, id: TaskId, kind: TaskEventKind) -> Vec<axle::domain::TaskEvent> {
        self.store
            .task_events(id)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == kind)
            .collect()
    }
}

fn requires(reqs: &[&str]) -> NewEstimate {
    NewEstimate {
        requirements: reqs.iter().map(|r| r.to_string()).collect(),
        ..NewEstimate::default()
    }
}

fn profile_input(entries: &[(&str, &str, Option<&str>)]) -> Vec<ProfileEntryInput> {
    entries
        .iter()
        .map(|(c, s, n)| ProfileEntryInput {
            capability: c.to_string(),
            state: s.to_string(),
            note: n.map(str::to_string),
        })
        .collect()
}

fn project(r: &Resolved) -> ProjectId {
    r.project.as_ref().unwrap().id
}

fn titles(view: &axle::service::sizing::FitView) -> Vec<String> {
    view.tasks.iter().map(|t| t.task.title.clone()).collect()
}

#[test]
fn validation_refuses_bad_sizes_requirements_and_profiles() {
    assert_eq!(parse_size("xl").unwrap(), TaskSize::Xl);
    assert_eq!(parse_size(" M ").unwrap(), TaskSize::M);
    for bad in ["", "XXL", "medium", "3"] {
        assert!(
            matches!(
                parse_size(bad),
                Err(SizingError::Invalid { field: "size", .. })
            ),
            "{bad}"
        );
    }
    let ok = parse_requirements(&["rust".into(), "git".into(), "rust".into()]).unwrap();
    assert_eq!(
        ok.as_slice().iter().map(|c| c.as_str()).collect::<Vec<_>>(),
        ["git", "rust"]
    );
    for bad in ["Rust", "has space", "-x", ""] {
        assert!(
            matches!(
                parse_requirements(&[bad.into()]),
                Err(SizingError::Invalid {
                    field: "requirements",
                    ..
                })
            ),
            "{bad}"
        );
    }
    let many: Vec<String> = (0..65).map(|i| format!("cap{i}")).collect();
    assert!(parse_requirements(&many).is_err());

    let err = |entries: &[(&str, &str, Option<&str>)]| parse_profile(&profile_input(entries));
    assert!(matches!(
        err(&[("rust", "expert", None)]),
        Err(SizingError::Invalid { field: "state", .. })
    ));
    assert!(matches!(
        err(&[("rust", "capable", None), ("rust", "incapable", None)]),
        Err(SizingError::Invalid {
            field: "capabilities",
            ..
        })
    ));
    let long = "n".repeat(501);
    assert!(matches!(
        err(&[("rust", "capable", Some(long.as_str()))]),
        Err(SizingError::Invalid { field: "note", .. })
    ));
    assert!(matches!(
        err(&[("rust", "capable", Some("bell\u{7}"))]),
        Err(SizingError::Invalid { field: "note", .. })
    ));
    let too_many: Vec<ProfileEntryInput> = (0..65)
        .map(|i| ProfileEntryInput {
            capability: format!("cap{i}"),
            state: "capable".into(),
            note: None,
        })
        .collect();
    assert!(parse_profile(&too_many).is_err());
    // Unknown without a note is the same as no entry.
    let p = err(&[("rust", "unknown", None), ("git", "Capable", Some("  "))]).unwrap();
    assert_eq!(p.0.len(), 1);
    assert_eq!(p.0.values().next().unwrap().note, None);
}

store_matrix!(
    create_validates_and_records_the_estimate,
    |store| async move {
        let env = Env::new(store);
        let me = env.session(HOME, "laptop").await;
        let home = project(&me);

        // A legacy create: M, no requirements, nothing extra in the created event.
        let legacy = env
            .create(Caller::Agent(&me), home, "legacy", NewEstimate::default())
            .await
            .unwrap();
        assert_eq!(legacy.size, TaskSize::M);
        assert!(legacy.requirements.is_empty());
        let created = env.events(legacy.id, TaskEventKind::Created).await;
        assert_eq!(created[0].payload, None);

        // An explicit estimate is stored with the task; the rationale is in the created event.
        let sized = env
            .create(
                Caller::Agent(&me),
                home,
                "sized",
                NewEstimate {
                    size: Some(TaskSize::L),
                    rationale: Some("  migration plus two backends  ".into()),
                    requirements: vec!["rust".into(), "postgres".into()],
                },
            )
            .await
            .unwrap();
        assert_eq!(sized.size, TaskSize::L);
        let reqs: Vec<&str> = sized
            .requirements
            .as_slice()
            .iter()
            .map(|c| c.as_str())
            .collect();
        assert_eq!(reqs, ["postgres", "rust"]);
        let created = env.events(sized.id, TaskEventKind::Created).await;
        let payload = created[0].payload.clone().unwrap();
        assert_eq!(payload["size"], "L");
        assert_eq!(payload["estimate_source"], "creator");
        assert_eq!(payload["estimate_rationale"], "migration plus two backends");

        // Invalid input is refused before anything is written.
        let before = env.store.count_tasks(&Default::default()).await.unwrap();
        let bad = env
            .create(Caller::Agent(&me), home, "bad", requires(&["Not Valid"]))
            .await;
        assert!(
            matches!(
                bad,
                Err(TaskError::InvalidField {
                    field: "requirements",
                    ..
                })
            ),
            "{bad:?}"
        );
        let long = env
            .create(
                Caller::Agent(&me),
                home,
                "bad",
                NewEstimate {
                    rationale: Some("r".repeat(501)),
                    ..NewEstimate::default()
                },
            )
            .await;
        assert!(matches!(
            long,
            Err(TaskError::InvalidField {
                field: "rationale",
                ..
            })
        ));
        assert_eq!(
            env.store.count_tasks(&Default::default()).await.unwrap(),
            before
        );
    }
);

store_matrix!(
    estimate_revision_needs_a_rationale_and_an_estimator,
    |store| async move {
        let env = Env::new(store);
        let me = env.session(HOME, "laptop").await;
        let peer = env.session(HOME, "desktop").await;
        let task = env
            .create(
                Caller::Agent(&me),
                project(&me),
                "t",
                NewEstimate::default(),
            )
            .await
            .unwrap();

        // No rationale: refused, nothing written.
        for blank in ["", "   \n"] {
            let refused = env
                .sizing
                .revise_estimate(Caller::Agent(&me), task.id, TaskSize::L, blank)
                .await;
            assert!(
                matches!(refused, Err(SizingError::RationaleRequired)),
                "{refused:?}"
            );
        }
        // The same size is not a revision.
        let same = env
            .sizing
            .revise_estimate(Caller::Agent(&me), task.id, TaskSize::M, "still medium")
            .await;
        assert!(matches!(same, Err(SizingError::SizeUnchanged(TaskSize::M))));
        // Another agent (not the creator) may not revise it.
        let other = env
            .sizing
            .revise_estimate(Caller::Agent(&peer), task.id, TaskSize::L, "looks bigger")
            .await;
        assert!(matches!(other, Err(SizingError::NotEstimator)), "{other:?}");
        assert_eq!(
            env.store.get_task(task.id).await.unwrap().unwrap().size,
            TaskSize::M
        );
        assert!(
            env.events(task.id, TaskEventKind::EstimateRevised)
                .await
                .is_empty()
        );

        // The creator revises with a rationale; then the human does.
        env.clock.advance(Duration::minutes(1));
        let revised = env
            .sizing
            .revise_estimate(
                Caller::Agent(&me),
                task.id,
                TaskSize::L,
                "  found a migration ",
            )
            .await
            .unwrap();
        assert_eq!(revised.size, TaskSize::L);
        env.clock.advance(Duration::minutes(1));
        env.sizing
            .revise_estimate(Caller::Human, task.id, TaskSize::Xl, "three subsystems")
            .await
            .unwrap();
        let history = env.events(task.id, TaskEventKind::EstimateRevised).await;
        assert_eq!(history.len(), 2);
        let first = history[0].payload.clone().unwrap();
        assert_eq!(first["previous_size"], "M");
        assert_eq!(first["size"], "L");
        assert_eq!(first["rationale"], "found a migration");
        assert_eq!(
            history[0].actor,
            axle::domain::Actor::Agent(me.agent.id, me.session.id)
        );
        assert_eq!(history[0].at, T0 + Duration::minutes(1));
        assert_eq!(history[1].payload.clone().unwrap()["previous_size"], "L");
        assert_eq!(history[1].actor, axle::domain::Actor::Human);

        // A closed task keeps its estimate.
        env.tasks.cancel(Caller::Human, task.id).await.unwrap();
        let closed = env
            .sizing
            .revise_estimate(Caller::Human, task.id, TaskSize::S, "smaller after all")
            .await;
        assert!(matches!(
            closed,
            Err(SizingError::Closed(TaskStatus::Cancelled))
        ));
        let missing = env
            .sizing
            .revise_estimate(Caller::Human, TaskId::new(), TaskSize::S, "x")
            .await;
        assert!(matches!(missing, Err(SizingError::TaskNotFound)));
    }
);

store_matrix!(requirement_edits_follow_the_edit_rule, |store| async move {
    let env = Env::new(store);
    let me = env.session(HOME, "laptop").await;
    let peer = env.session(HOME, "desktop").await;
    let task = env
        .create(Caller::Agent(&me), project(&me), "t", requires(&["rust"]))
        .await
        .unwrap();

    let refused = env
        .sizing
        .set_requirements(Caller::Agent(&peer), task.id, &["go".into()])
        .await;
    assert!(matches!(refused, Err(SizingError::NotOwner)), "{refused:?}");
    let invalid = env
        .sizing
        .set_requirements(Caller::Agent(&me), task.id, &["GO".into()])
        .await;
    assert!(matches!(invalid, Err(SizingError::Invalid { .. })));

    let changed = env
        .sizing
        .set_requirements(Caller::Agent(&me), task.id, &["go".into(), "rust".into()])
        .await
        .unwrap();
    assert_eq!(changed.requirements.as_slice().len(), 2);
    // The same list writes nothing.
    env.sizing
        .set_requirements(Caller::Agent(&me), task.id, &["rust".into(), "go".into()])
        .await
        .unwrap();
    let events = env
        .events(task.id, TaskEventKind::RequirementsChanged)
        .await;
    assert_eq!(events.len(), 1);
    let payload = events[0].payload.clone().unwrap();
    assert_eq!(
        payload["previous_requirements"],
        serde_json::json!(["rust"])
    );
    assert_eq!(payload["requirements"], serde_json::json!(["go", "rust"]));

    // The human may edit any open task, but nobody a closed one.
    env.sizing
        .set_requirements(Caller::Human, task.id, &[])
        .await
        .unwrap();
    env.tasks.cancel(Caller::Human, task.id).await.unwrap();
    let closed = env
        .sizing
        .set_requirements(Caller::Human, task.id, &["rust".into()])
        .await;
    assert!(
        matches!(closed, Err(SizingError::Closed(TaskStatus::Cancelled))),
        "{closed:?}"
    );
});

store_matrix!(
    only_the_agent_or_the_human_edits_a_profile,
    |store| async move {
        let env = Env::new(store);
        let me = env.session(HOME, "laptop").await;
        let peer = env.session(HOME, "desktop").await;

        // The default profile is empty: unknown everywhere.
        let empty = env
            .sizing
            .profile(Caller::Agent(&me), me.agent.id)
            .await
            .unwrap();
        assert_eq!(empty, CapabilityProfile::default());

        let entries = profile_input(&[("rust", "capable", Some(SECRET))]);
        let refused = env
            .sizing
            .set_profile(Caller::Agent(&peer), me.agent.id, &entries)
            .await;
        assert!(
            matches!(refused, Err(SizingError::NotProfileOwner)),
            "{refused:?}"
        );
        let read = env.sizing.profile(Caller::Agent(&peer), me.agent.id).await;
        assert!(matches!(read, Err(SizingError::NotProfileOwner)));
        assert_eq!(
            env.store.agent_capabilities(me.agent.id).await.unwrap(),
            Some(CapabilityProfile::default())
        );

        let mine = env
            .sizing
            .set_profile(Caller::Agent(&me), me.agent.id, &entries)
            .await
            .unwrap();
        assert_eq!(
            env.sizing
                .profile(Caller::Agent(&me), me.agent.id)
                .await
                .unwrap(),
            mine
        );
        // The human may edit any agent's profile.
        env.sizing
            .set_profile(
                Caller::Human,
                peer.agent.id,
                &profile_input(&[("go", "incapable", None)]),
            )
            .await
            .unwrap();
        let peers = env
            .sizing
            .profile(Caller::Human, peer.agent.id)
            .await
            .unwrap();
        assert_eq!(peers.0.len(), 1);
        let unknown_agent = env
            .sizing
            .set_profile(Caller::Human, axle::domain::AgentId::new(), &entries)
            .await;
        assert!(matches!(unknown_agent, Err(SizingError::AgentNotFound)));
    }
);

store_matrix!(
    unknown_stays_eligible_and_incapable_fails_the_claim,
    |store| async move {
        let env = Env::new(store);
        let me = env.session(HOME, "laptop").await;
        let home = project(&me);
        env.clock.advance(Duration::seconds(1));
        let rust = env.needs(home, "rust work", &["rust"]).await;
        env.clock.advance(Duration::seconds(1));
        let go = env.needs(home, "go work", &["go"]).await;
        env.clock.advance(Duration::seconds(1));

        // Nothing declared: both are claimable (unknown is not a failure).
        let listed = env.tasks.claimable(&me, home, 10).await.unwrap();
        assert_eq!(listed.total, 2);
        assert!(
            env.sizing
                .unmet_requirements(me.agent.id, rust.id)
                .await
                .unwrap()
                .is_empty()
        );

        // Declared incapable of rust: that task drops out of every claim path; go stays.
        env.declare(&me, &[("rust", "incapable", Some(SECRET))])
            .await;
        let listed = env.tasks.claimable(&me, home, 10).await.unwrap();
        assert_eq!(listed.total, 1);
        assert_eq!(listed.tasks[0].id, go.id);
        let unmet = env
            .sizing
            .unmet_requirements(me.agent.id, rust.id)
            .await
            .unwrap();
        assert_eq!(unmet.len(), 1);
        assert_eq!(unmet[0].as_str(), "rust");
        assert!(matches!(
            env.tasks.claim(&me, rust.id).await.unwrap(),
            ClaimOutcome::NotEligible
        ));
        assert_eq!(
            env.store.get_task(rust.id).await.unwrap().unwrap().status,
            TaskStatus::Open
        );
        // `claim_next` skips the failing (older) task and takes the next one.
        let next = env.tasks.claim_next(&me, home).await.unwrap().unwrap();
        assert_eq!(next.id, go.id);
        assert!(env.tasks.claim_next(&me, home).await.unwrap().is_none());

        // Capable satisfies it.
        env.declare(&me, &[("rust", "capable", None)]).await;
        assert!(matches!(
            env.tasks.claim(&me, rust.id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
    }
);

store_matrix!(existing_claim_behaviour_is_unchanged, |store| async move {
    let env = Env::new(store);
    let me = env.session(HOME, "laptop").await;
    let peer = env.session(HOME, "desktop").await;
    let stranger = env.session(OTHER, "laptop").await;
    let home = project(&me);
    // A task without requirements, for an agent with a profile full of incapable entries.
    env.declare(
        &me,
        &[("rust", "incapable", None), ("go", "incapable", None)],
    )
    .await;
    let plain = env.needs(home, "plain", &[]).await;
    // Another project's agent is still not eligible, whatever its profile.
    assert!(matches!(
        env.tasks.claim(&stranger, plain.id).await.unwrap(),
        ClaimOutcome::NotEligible
    ));
    assert!(matches!(
        env.tasks.claim(&me, plain.id).await.unwrap(),
        ClaimOutcome::Claimed(_)
    ));
    assert!(matches!(
        env.tasks.claim(&peer, plain.id).await.unwrap(),
        ClaimOutcome::AlreadyOwned { .. }
    ));
    // Missing tasks and closed tasks answer as before.
    assert!(matches!(
        env.tasks.claim(&me, TaskId::new()).await.unwrap(),
        ClaimOutcome::NotFound
    ));
    let closed = env.needs(home, "closed", &["rust"]).await;
    env.tasks.cancel(Caller::Human, closed.id).await.unwrap();
    assert!(matches!(
        env.tasks.claim(&peer, closed.id).await.unwrap(),
        ClaimOutcome::Closed(TaskStatus::Cancelled)
    ));
    // `claim_next` still takes the highest priority first among eligible work.
    env.clock.advance(Duration::seconds(1));
    let low = env
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: home,
                title: "low".into(),
                body: "b".into(),
                priority: Some(axle::domain::Priority::Low),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    env.clock.advance(Duration::seconds(1));
    let high = env
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: home,
                title: "high".into(),
                body: "b".into(),
                priority: Some(axle::domain::Priority::High),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        env.tasks.claim_next(&peer, home).await.unwrap().unwrap().id,
        high.id
    );
    assert_eq!(
        env.tasks.claim_next(&peer, home).await.unwrap().unwrap().id,
        low.id
    );
});

store_matrix!(
    fit_ranking_is_deterministic_with_aging_and_show_all,
    |store| async move {
        let env = Env::new(store);
        let me = env.session(HOME, "laptop").await;
        let home = project(&me);
        env.declare(
            &me,
            &[
                ("rust", "capable", Some(SECRET)),
                ("go", "incapable", Some(SECRET)),
                ("sql", "capable", None),
            ],
        )
        .await;

        // Day 0: an unknown-fit task (docs only), and an incapable one.
        let old_unknown = env.needs(home, "old unknown", &["docs"]).await;
        let incapable_task = env.needs(home, "incapable", &["go"]).await;
        env.clock.advance(Duration::days(5));
        // Day 5: the rest, two of them created at the same instant (a tie down to the id).
        let full = env.needs(home, "full match", &["rust", "sql"]).await;
        let tie_a = env.needs(home, "tie", &[]).await;
        let tie_b = env.needs(home, "tie", &[]).await;
        let partial = env.needs(home, "partial", &["rust", "docs", "ci"]).await;
        let new_unknown = env.needs(home, "new unknown", &["docs"]).await;
        let all = || {
            [&old_unknown, &full, &tie_a, &tie_b, &partial, &new_unknown]
                .map(|t| (*t).clone())
                .to_vec()
        };
        let profile = env
            .store
            .agent_capabilities(me.agent.id)
            .await
            .unwrap()
            .unwrap();
        let now = env.clock.now();

        // Ordinary view: the fresh unknown-fit task is hidden (counted), the old one has aged
        // in; the incapable one is never listed.
        let mut with_incapable = all();
        with_incapable.push(incapable_task.clone());
        let view = rank_tasks(&profile, with_incapable.clone(), false, now);
        assert_eq!(view.hidden_unknown, 1);
        assert_eq!(view.incapable, 1);
        assert_eq!(
            titles(&view),
            ["full match", "tie", "tie", "old unknown", "partial"]
        );
        // Scores: full 100; ties neutral 50; old unknown 0 + 4 days of aging = 40; partial 33.
        let scores: Vec<u8> = view.tasks.iter().map(|t| t.aged_score).collect();
        assert_eq!(scores, [100, 50, 50, 40, 33]);
        // The tie is broken by id, ascending, whatever the input order.
        let (first, second) = if tie_a.id.as_uuid() < tie_b.id.as_uuid() {
            (tie_a.id, tie_b.id)
        } else {
            (tie_b.id, tie_a.id)
        };
        assert_eq!(view.tasks[1].task.id, first);
        assert_eq!(view.tasks[2].task.id, second);
        let mut reversed = with_incapable;
        reversed.reverse();
        assert_eq!(rank_tasks(&profile, reversed, false, now), view);

        // Show-all lists every eligible task, the incapable one still excepted.
        let everything = rank_tasks(&profile, all(), true, now);
        assert_eq!(everything.hidden_unknown, 0);
        assert_eq!(everything.tasks.len(), 6);
        assert_eq!(everything.tasks.last().unwrap().task.id, new_unknown.id);

        // Aging: four days on, the new unknown task has aged into the ordinary view (0 -> 40),
        // the older one first at the cap; every other task gained its bonus too.
        let later = now + Duration::days(4);
        let aged = rank_tasks(&profile, all(), false, later);
        assert_eq!(aged.hidden_unknown, 0);
        assert_eq!(
            titles(&aged),
            [
                "full match",
                "tie",
                "tie",
                "partial",
                "old unknown",
                "new unknown"
            ]
        );
        let scores: Vec<u8> = aged.tasks.iter().map(|t| t.aged_score).collect();
        assert_eq!(scores, [100, 90, 90, 73, 40, 40]);

        // The service view over the claim gates: the incapable task is not even a candidate.
        let recommended = env.sizing.recommend(&me, home, 10, false).await.unwrap();
        assert_eq!(recommended.incapable, 0);
        assert_eq!(recommended.hidden_unknown, 1);
        assert_eq!(recommended.tasks[0].task.id, full.id);
        let shown = env.sizing.recommend(&me, home, 10, true).await.unwrap();
        assert_eq!(shown.tasks.len(), 6);
        let limited = env.sizing.recommend(&me, home, 2, true).await.unwrap();
        assert_eq!(limited.tasks.len(), 2);
    }
);

store_matrix!(priority_ranks_before_fit, |store| async move {
    let env = Env::new(store);
    let me = env.session(HOME, "laptop").await;
    let home = project(&me);
    env.declare(&me, &[("rust", "capable", None)]).await;
    let mut good = env.needs(home, "normal good fit", &["rust"]).await;
    let mut poor = env
        .needs(home, "high poor fit", &["rust", "docs", "ci"])
        .await;
    good.priority = axle::domain::Priority::Normal;
    poor.priority = axle::domain::Priority::High;
    let profile = env
        .store
        .agent_capabilities(me.agent.id)
        .await
        .unwrap()
        .unwrap();
    let view = rank_tasks(&profile, vec![good, poor], false, env.clock.now());
    assert_eq!(titles(&view), ["high poor fit", "normal good fit"]);
    // The poorer fit still ranks first: priority decides before fit.
    assert!(view.tasks[0].aged_score < view.tasks[1].aged_score);
});

store_matrix!(
    fit_explanations_never_include_profile_notes,
    |store| async move {
        let env = Env::new(store);
        let me = env.session(HOME, "laptop").await;
        let home = project(&me);
        env.declare(
            &me,
            &[
                ("rust", "capable", Some(SECRET)),
                ("go", "incapable", Some(SECRET)),
                ("docs", "unknown", Some(SECRET)),
            ],
        )
        .await;
        let profile = env
            .store
            .agent_capabilities(me.agent.id)
            .await
            .unwrap()
            .unwrap();
        // The note is stored, for the agent and the human.
        assert!(format!("{profile:?}").contains(SECRET));

        for (reqs, category) in [
            (vec!["rust"], FitCategory::Match),
            (vec!["rust", "docs"], FitCategory::Partial),
            (vec!["docs"], FitCategory::Unknown),
            (vec!["go", "rust"], FitCategory::Incapable),
            (vec![], FitCategory::NoRequirements),
        ] {
            let task = env.needs(home, "t", &reqs).await;
            let (_, explanation) = explain(&task.requirements, &profile);
            assert_eq!(explanation.category, category);
            let json = serde_json::to_string(&explanation).unwrap();
            assert!(!json.contains(SECRET), "{json}");
            assert!(!explanation.summary().contains(SECRET));
            assert!(!format!("{explanation:?}").contains(SECRET));
        }
        let view = env.sizing.recommend(&me, home, 10, true).await.unwrap();
        assert!(!view.tasks.is_empty());
        for ranked in &view.tasks {
            assert!(!format!("{:?}", ranked.explanation).contains(SECRET));
            assert!(!ranked.explanation.summary().contains(SECRET));
        }
    }
);

store_matrix!(
    an_unchanged_requirement_list_is_still_authorized,
    |store| async move {
        let env = Env::new(store);
        let me = env.session(HOME, "laptop").await;
        let peer = env.session(HOME, "desktop").await;
        let task = env
            .create(Caller::Agent(&me), project(&me), "t", requires(&["rust"]))
            .await
            .unwrap();
        // The same list from someone who may not edit it is refused, not `Unchanged`.
        let refused = env
            .sizing
            .set_requirements(Caller::Agent(&peer), task.id, &["rust".into()])
            .await;
        assert!(matches!(refused, Err(SizingError::NotOwner)), "{refused:?}");
        env.tasks.cancel(Caller::Human, task.id).await.unwrap();
        let closed = env
            .sizing
            .set_requirements(Caller::Human, task.id, &["rust".into()])
            .await;
        assert!(
            matches!(closed, Err(SizingError::Closed(TaskStatus::Cancelled))),
            "{closed:?}"
        );
    }
);

store_matrix!(recommend_ranks_the_whole_eligible_set, |store| async move {
    let paused = common::pausing_store::PausingStore::new(store);
    let env = Env::new(paused.clone());
    let me = env.session(HOME, "laptop").await;
    let home = project(&me);
    env.declare(&me, &[("rust", "capable", None)]).await;
    // More than a first page of unknown-fit tasks, all ahead of the one fitting task in the
    // claim order (older, same priority).
    for i in 0..205 {
        env.needs(home, &format!("unknown {i}"), &["docs"]).await;
    }
    env.clock.advance(Duration::seconds(1));
    let fitting = env.needs(home, "fitting", &["rust"]).await;

    let ordinary = env.sizing.recommend(&me, home, 10, false).await.unwrap();
    assert_eq!(ordinary.hidden_unknown, 205);
    assert_eq!(ordinary.tasks.len(), 1);
    assert_eq!(ordinary.tasks[0].task.id, fitting.id);
    let all = env.sizing.recommend(&me, home, 300, true).await.unwrap();
    assert_eq!(all.tasks.len(), 206);
    assert_eq!(all.tasks[0].task.id, fitting.id);
    // One read each: a second, sized by the first's total, could miss tasks that became
    // claimable in between.
    assert_eq!(paused.calls("claimable_tasks"), 2);
});
