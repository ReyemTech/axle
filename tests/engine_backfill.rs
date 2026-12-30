//! The marks backfill: before the engine acts for a rule set to `engine`, what the old poller
//! already did is seeded, so the engine never repeats a review request or a note; the
//! poller's records made while the engine owned the rule (a CI event or conflict episode with
//! no note) never count; and it is idempotent.

use crate::common;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axle::clock::TestClock;
use axle::delivery::engine::backfill::{BackfillPr, backfill};
use axle::delivery::engine::compare::{NoteSeen, OldEvidence};
use axle::delivery::engine::decide::{Action, ActionKind, Decision, RuleId};
use axle::delivery::engine::execute::{Executor, LivePr, PrDecisions};
use axle::delivery::engine::model::PrSnapshot;
use axle::delivery::engine::owners::Owner;
use axle::delivery::engine::perform::{PerformTarget, Performed, Performer};
use axle::domain::{Actor, SessionId, Task, TaskEvent, TaskEventKind, TaskPr};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::{ActionOutcome, EngineActionFilter, PrKey, ReviewMark, ReviewMarkWrite, Store};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);
const HEAD: &str = "aaaaaaaa1";

#[derive(Default)]
struct Fake(Mutex<usize>);

#[async_trait]
impl Performer for Fake {
    async fn perform(&self, _: &Action, _: &PerformTarget<'_>) -> Performed {
        *self.0.lock().unwrap() += 1;
        Performed::Sent("sent".into())
    }
}

fn key() -> PrKey {
    PrKey {
        forge: "github".into(),
        host: "github.com".into(),
        repo_path: "acme/web".into(),
        number: 9,
    }
}

struct Fx {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    task: Task,
}

async fn fx(store: Arc<dyn Store>) -> Fx {
    let clock = Arc::new(TestClock::new(T0));
    let tasks = TaskService::new(
        store.clone(),
        clock.clone(),
        Duration::minutes(15),
        Duration::hours(2),
        Duration::seconds(90),
    );
    let delivery = DeliveryService::new(store.clone(), clock.clone());
    let owner = IdentityService::resolve(
        &*store,
        &*clock,
        IdentityInput {
            project_key: Some("github.com/acme/web".into()),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: common::token(&*store).await,
            folder: None,
        },
    )
    .await
    .unwrap();
    let p = owner.project.clone().unwrap();
    delivery
        .set_stages(
            &p,
            vec![
                axle::domain::DeliveryStage::InPr,
                axle::domain::DeliveryStage::Merged,
            ],
        )
        .await
        .unwrap();
    let t = tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: p.id,
                title: "t".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    tasks.claim(&owner, t.id).await.unwrap();
    delivery
        .link_pr(Caller::Human, t.id, "https://github.com/acme/web/pull/9")
        .await
        .unwrap();
    store
        .update_pr_snapshot(
            &axle::store::PrSnapshot {
                repo: "acme/web".into(),
                number: 9,
                state: axle::domain::PrState::Open,
                title: "t".into(),
                head_ref: "feat".into(),
                head_sha: HEAD.into(),
                base_ref: "main".into(),
                default_branch: Some("main".into()),
                merged_at: None,
                merge_commit_sha: None,
                mergeable: Some("clean".into()),
                opened_at: None,
            },
            T0,
        )
        .await
        .unwrap();
    let task = store.get_task(t.id).await.unwrap().unwrap();
    Fx { store, clock, task }
}

fn snapshot(threads: serde_json::Value) -> PrSnapshot {
    serde_json::from_value(serde_json::json!({
        "repo": {"forge": "github", "host": "github.com", "path": "acme/web"},
        "change": {
            "number": 9, "state": "open", "draft": false, "title": "t",
            "author": {"login": "octo", "bot": false},
            "source_branch": "feat", "target_branch": "main", "default_branch": "main",
            "head_sha": HEAD, "base_sha": "base", "mergeable": true,
            "merge_state": "clean", "commits": [], "commits_complete": true, "files": [],
            "files_complete": true, "patch_hash": null, "merge_commit_sha": null,
            "merged_at": null, "merge_method": null
        },
        "checks": {"rollup": "failing", "complete": true, "items": []},
        "reviews": {"items": []},
        "threads": {"items": threads, "complete": true},
        "conversation": {"comments": [], "complete": true},
        "taken_at": "2026-12-09T09:00:00Z",
        "observed_with": "env:AXL_GITHUB_TOKEN"
    }))
    .unwrap()
}

fn act(rule: RuleId, kind: ActionKind) -> Decision {
    Decision::Act(Action {
        rule,
        idempotency_key: format!("{}:github.com/acme/web#9@{HEAD}", rule.as_str()),
        reason: "due".into(),
        kind,
    })
}

/// A note as the old poller writes it: its body links the PR in `acme/web`.
fn note(subject: &str, at: OffsetDateTime) -> NoteSeen {
    note_in("acme/web", subject, at)
}

fn note_in(repo: &str, subject: &str, at: OffsetDateTime) -> NoteSeen {
    NoteSeen {
        subject: subject.into(),
        body: format!(
            "{subject}: build\n\nChecks: https://github.com/{repo}/pull/9/checks\n\nHead: {HEAD}"
        ),
        at,
    }
}

/// `act`, its key scoped after `after` as a timeout re-request or a completion after a
/// reopen is.
fn act_after(rule: RuleId, kind: ActionKind, after: OffsetDateTime) -> Decision {
    let Decision::Act(mut a) = act(rule, kind) else {
        unreachable!()
    };
    a.idempotency_key = format!("{}:after:{}", a.idempotency_key, after.unix_timestamp());
    Decision::Act(a)
}

fn event(f: &Fx, kind: TaskEventKind, payload: serde_json::Value) -> TaskEvent {
    TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: f.task.id,
        at: T0,
        actor: Actor::Human,
        kind,
        note: None,
        payload: Some(payload),
    }
}

/// Backfills `decision` with the evidence given, then runs the live executor on it; returns
/// how often the performer was called and the newest row's reason.
async fn backfill_then_run(
    f: &Fx,
    pr: &TaskPr,
    snap: &PrSnapshot,
    decision: Decision,
    notes: &[NoteSeen],
    events: &[TaskEvent],
) -> (usize, String, usize) {
    backfill_then_run_staged(f, pr, snap, decision, notes, events, &[]).await
}

/// `backfill_then_run` with the task's stage rows as evidence.
async fn backfill_then_run_staged(
    f: &Fx,
    pr: &TaskPr,
    snap: &PrSnapshot,
    decision: Decision,
    notes: &[NoteSeen],
    events: &[TaskEvent],
    stages: &[axle::domain::TaskStageRow],
) -> (usize, String, usize) {
    let k = key();
    let ds = vec![decision];
    let evidence = OldEvidence {
        repo: "acme/web",
        number: 9,
        head: HEAD,
        marks: &pr.review_marks,
        notes,
        events,
        stages,
        merge_sha: None,
        since: OffsetDateTime::UNIX_EPOCH,
    };
    let owner = |_: &str| Owner::Engine;
    let b = BackfillPr {
        key: &k,
        task_id: f.task.id.as_uuid(),
        pr,
        snapshot: snap,
        decisions: &ds,
        owner: &owner,
        evidence: &evidence,
        now: T0,
    };
    let first = backfill(&*f.store, &b).await.unwrap();
    let again = backfill(&*f.store, &b).await.unwrap();
    assert_eq!((again.marks, again.seeded), (0, 0), "idempotent");
    let fake = Arc::new(Fake::default());
    let ex = Executor::shadow(f.store.clone()).live(fake.clone());
    let owners = ds
        .iter()
        .map(|d| (d.rule().as_str().to_string(), Owner::Engine))
        .collect();
    ex.run(
        &PrDecisions {
            key: &k,
            head_sha: HEAD,
            task_id: Some(f.task.id.as_uuid()),
            credential: None,
            decisions: &ds,
            snapshot_taken_at: None,
            source: None,
        },
        Some(&LivePr {
            project: f.task.project_id,
            owners: &owners,
            task: &f.task,
            pr,
            snapshot: snap,
            review_max_rounds: 5,
            merge_queue_attempts: 3,
        }),
        T0,
    )
    .await
    .unwrap();
    let row = f
        .store
        .list_engine_actions(&EngineActionFilter::default())
        .await
        .unwrap()
        .remove(0);
    let calls = *fake.0.lock().unwrap();
    if calls == 0 {
        assert_eq!(row.outcome, ActionOutcome::Skipped);
    }
    (calls, row.reason, first.seeded)
}

store_matrix!(backfill_prevents_a_second_review_request, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store).await;
    // The old poller asked for a round on the head.
    assert!(
        f.store
            .mark_review(&ReviewMarkWrite {
                at: time::OffsetDateTime::now_utc(),
                task: f.task.id,
                repo: "acme/web".into(),
                number: 9,
                mark: ReviewMark::Request {
                    head: HEAD.into(),
                    rounds: 2,
                },
                note: None,
            })
            .await
            .unwrap()
    );
    let pr = f.store.task_pr(f.task.id).await.unwrap().unwrap();
    let mut snap = snapshot(serde_json::json!([]));
    // The poller's request comment: the mark names it, so its author is read from it alone.
    snap.conversation.comments.push(
        serde_json::from_value(serde_json::json!({
            "id": "IC_request", "author": {"login": "axle-engine[bot]", "bot": true},
            "body": "@codex review\n\n<!-- axl:review-request -->",
            "created_at": "2026-12-09T08:50:00Z", "url": null
        }))
        .unwrap(),
    );
    let (calls, reason, seeded) = backfill_then_run(
        &f,
        &pr,
        &snap,
        act(
            RuleId::REVIEW_ROUND,
            ActionKind::RequestReview {
                service: "codex",
                round: 2,
                counted: true,
            },
        ),
        &[],
        &[],
    )
    .await;
    assert_eq!((calls, seeded), (0, 1));
    assert!(
        reason.starts_with("already done by the old poller"),
        "{reason}"
    );
    // The request mark is where the review_round rule reads it.
    let marks = f.store.engine_marks(&key()).await.unwrap();
    assert!(
        marks.iter().any(|m| m.detail["requested_head"] == HEAD
            && m.detail["at"] == "2026-12-09T08:50:00Z"
            && m.detail["request_comment"] == "IC_request"),
        "{marks:?}"
    );
});

store_matrix!(backfill_ignores_a_ci_event_without_a_note, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store).await;
    let pr = f.store.task_pr(f.task.id).await.unwrap().unwrap();
    let snap = snapshot(serde_json::json!([]));
    let failing = event(
        &f,
        TaskEventKind::CiChanged,
        serde_json::json!({"state": "failing", "head_sha": HEAD, "number": 9}),
    );
    let ci = || {
        act(
            RuleId::CI_NOTE,
            ActionKind::NoteCiFailing { failing: vec![] },
        )
    };
    // The poller wrote the event while the engine owned the note: not done.
    let (calls, _, seeded) =
        backfill_then_run(&f, &pr, &snap, ci(), &[], std::slice::from_ref(&failing)).await;
    assert_eq!((calls, seeded), (1, 0));
});

store_matrix!(backfill_seeds_a_ci_note_the_poller_posted, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store).await;
    let pr = f.store.task_pr(f.task.id).await.unwrap().unwrap();
    let snap = snapshot(serde_json::json!([]));
    let failing = event(
        &f,
        TaskEventKind::CiChanged,
        serde_json::json!({"state": "failing", "head_sha": HEAD, "number": 9}),
    );
    let (calls, reason, seeded) = backfill_then_run(
        &f,
        &pr,
        &snap,
        act(
            RuleId::CI_NOTE,
            ActionKind::NoteCiFailing { failing: vec![] },
        ),
        &[note("CI failing on PR #9", T0)],
        &[failing],
    )
    .await;
    assert_eq!((calls, seeded), (0, 1), "{reason}");
});

store_matrix!(
    backfill_ignores_a_note_older_than_the_feedback,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let pr = f.store.task_pr(f.task.id).await.unwrap().unwrap();
        let snap = snapshot(serde_json::json!([{
            "resolved": false, "outdated": false, "path": "src/a.rs", "line": 3,
            "first": {"id": "c1", "author": {"login": "bob", "bot": false},
                      "body": "rename", "created_at": "2026-12-09T08:50:00Z", "url": null}
        }]));
        let findings = || {
            act(
                RuleId::FINDINGS_NOTE,
                ActionKind::NoteFindings {
                    items: 1,
                    changes_requested: false,
                },
            )
        };
        // A poller note from before the comment does not cover it.
        let (calls, _, _) = backfill_then_run(
            &f,
            &pr,
            &snap,
            findings(),
            &[note(
                "New review comments on PR #9",
                T0 - Duration::hours(1),
            )],
            &[],
        )
        .await;
        assert_eq!(calls, 1);
    }
);

store_matrix!(backfill_seeds_findings_the_poller_noted, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store).await;
    let pr = f.store.task_pr(f.task.id).await.unwrap().unwrap();
    let snap = snapshot(serde_json::json!([{
        "resolved": false, "outdated": false, "path": "src/a.rs", "line": 3,
        "first": {"id": "c1", "author": {"login": "bob", "bot": false},
                  "body": "rename", "created_at": "2026-12-09T08:50:00Z", "url": null}
    }]));
    let (calls, _, seeded) = backfill_then_run(
        &f,
        &pr,
        &snap,
        act(
            RuleId::FINDINGS_NOTE,
            ActionKind::NoteFindings {
                items: 1,
                changes_requested: false,
            },
        ),
        &[note(
            "New review comments on PR #9",
            T0 - Duration::minutes(5),
        )],
        &[],
    )
    .await;
    assert_eq!((calls, seeded), (0, 1));
});

store_matrix!(backfill_prevents_a_second_conflict_note, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store).await;
    let pr = f.store.task_pr(f.task.id).await.unwrap().unwrap();
    let snap = snapshot(serde_json::json!([]));
    let episode = event(
        &f,
        TaskEventKind::PrConflict,
        serde_json::json!({"conflicting": true, "head_sha": HEAD, "number": 9}),
    );
    let (calls, _, seeded) = backfill_then_run(
        &f,
        &pr,
        &snap,
        act(
            RuleId::CONFLICT_NOTE,
            ActionKind::NoteConflict {
                base: "main".into(),
                parent: None,
            },
        ),
        &[note("PR #9 conflicts with main", T0)],
        &[episode],
    )
    .await;
    assert_eq!((calls, seeded), (0, 1));
});

store_matrix!(backfill_ignores_an_episode_without_a_note, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store).await;
    let pr = f.store.task_pr(f.task.id).await.unwrap().unwrap();
    let snap = snapshot(serde_json::json!([]));
    let episode = event(
        &f,
        TaskEventKind::PrConflict,
        serde_json::json!({"conflicting": true, "head_sha": HEAD, "number": 9}),
    );
    let (calls, _, seeded) = backfill_then_run(
        &f,
        &pr,
        &snap,
        act(
            RuleId::CONFLICT_NOTE,
            ActionKind::NoteConflict {
                base: "main".into(),
                parent: None,
            },
        ),
        &[],
        &[episode],
    )
    .await;
    assert_eq!((calls, seeded), (1, 0));
});

store_matrix!(backfill_at_start_for_every_in_flight_pr, |store: Arc<
    dyn Store,
>| async move {
    use axle::delivery::engine::review::Codex;
    use axle::delivery::engine::rules::RulePass;
    let f = fx(store).await;
    f.store
        .mark_review(&ReviewMarkWrite {
            at: time::OffsetDateTime::now_utc(),
            task: f.task.id,
            repo: "acme/web".into(),
            number: 9,
            mark: ReviewMark::Request {
                head: HEAD.into(),
                rounds: 2,
            },
            note: None,
        })
        .await
        .unwrap();
    let snap = snapshot(serde_json::json!([]));
    let k = snap.key();
    let json = snap.to_json();
    f.store
        .upsert_pr_snapshot(&axle::store::SnapshotWrite {
            key: &k,
            head_sha: HEAD,
            base_sha: "base",
            state: "open",
            draft: false,
            ci: "failing",
            merge_state: "clean",
            patch_hash: None,
            snapshot: &json,
            credential: "env:AXL_GITHUB_TOKEN",
            taken_at: T0,
        })
        .await
        .unwrap();
    let pass = |fake: Arc<Fake>| {
        let log: axle::delivery::engine::log::LogSink = Arc::new(|_| {});
        RulePass::new(
            f.store.clone(),
            f.clock.clone(),
            "github.com".into(),
            None,
            Arc::new(Codex),
            log,
        )
        .with_live(fake)
    };
    let fake = Arc::new(Fake::default());
    // Every built-in rule is on the engine: a pre-DE 8/8 server's review marks are read.
    let r = pass(fake.clone()).backfill_all().await;
    assert!(r.backfilled >= 1, "{r:?}");
    assert_eq!(
        *fake.0.lock().unwrap(),
        0,
        "the start-up backfill acts on nothing"
    );
    assert!(
        f.store
            .list_engine_actions(&EngineActionFilter::default())
            .await
            .unwrap()
            .is_empty()
    );
    let marks = f.store.engine_marks(&key()).await.unwrap();
    assert!(marks.iter().any(|m| m.detail["requested_head"] == HEAD));
    assert_eq!(pass(fake).backfill_all().await.backfilled, 0, "idempotent");
});

store_matrix!(
    backfill_does_not_count_an_old_request_for_a_re_request,
    |store: Arc<dyn Store>| async move {
        // The poller's request mark is on the head, but the engine's action is the re-request
        // after that request lapsed: only an Axle request comment after the lapse proves it.
        let f = fx(store).await;
        assert!(
            f.store
                .mark_review(&ReviewMarkWrite {
                    at: time::OffsetDateTime::now_utc(),
                    task: f.task.id,
                    repo: "acme/web".into(),
                    number: 9,
                    mark: ReviewMark::Request {
                        head: HEAD.into(),
                        rounds: 2,
                    },
                    note: None,
                })
                .await
                .unwrap()
        );
        let pr = f.store.task_pr(f.task.id).await.unwrap().unwrap();
        let snap = snapshot(serde_json::json!([]));
        let (calls, _, seeded) = backfill_then_run(
            &f,
            &pr,
            &snap,
            act_after(
                RuleId::REVIEW_ROUND,
                ActionKind::RequestReview {
                    service: "codex",
                    round: 2,
                    counted: true,
                },
                T0 - Duration::hours(1),
            ),
            &[],
            &[],
        )
        .await;
        assert_eq!((calls, seeded), (1, 0));
    }
);

store_matrix!(
    backfill_does_not_count_a_completion_before_the_reopen,
    |store: Arc<dyn Store>| async move {
        // The task was completed clean at T0-2h and reopened; the engine's completion after the
        // reopen is a new episode, so the earlier completion does not mark it done.
        let f = fx(store).await;
        let pr = f.store.task_pr(f.task.id).await.unwrap().unwrap();
        let snap = snapshot(serde_json::json!([]));
        let completed = T0 - Duration::hours(2);
        let done = TaskEvent {
            at: completed,
            ..event(
                &f,
                TaskEventKind::Done,
                serde_json::json!({"auto": "clean_pr", "head_sha": HEAD}),
            )
        };
        let (_, reason, seeded) = backfill_then_run(
            &f,
            &pr,
            &snap,
            act_after(
                RuleId::AUTO_COMPLETE,
                ActionKind::CompleteClean {
                    prs: vec![9],
                    heads: vec![HEAD.into()],
                    repos: vec!["acme/web".into()],
                },
                completed,
            ),
            &[],
            std::slice::from_ref(&done),
        )
        .await;
        assert_eq!(seeded, 0, "{reason}");
    }
);

store_matrix!(
    backfill_ignores_a_ci_note_for_the_same_number_in_another_repo,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let pr = f.store.task_pr(f.task.id).await.unwrap().unwrap();
        let snap = snapshot(serde_json::json!([]));
        let failing = event(
            &f,
            TaskEventKind::CiChanged,
            serde_json::json!({"state": "failing", "head_sha": HEAD, "number": 9}),
        );
        let (calls, _, seeded) = backfill_then_run(
            &f,
            &pr,
            &snap,
            act(
                RuleId::CI_NOTE,
                ActionKind::NoteCiFailing { failing: vec![] },
            ),
            &[
                note_in("acme/api", "CI failing on PR #9", T0),
                note("CI failing on PR #91", T0),
            ],
            &[failing],
        )
        .await;
        assert_eq!((calls, seeded), (1, 0));
    }
);

store_matrix!(
    backfill_matches_a_ci_note_from_before_notes_named_their_head,
    |store: Arc<dyn Store>| async move {
        // A note the previous release's poller wrote has no `Head:` line; its failing event at
        // this head ties it to the head, so the switch does not post the note again. A note
        // naming another head does not count.
        let f = fx(store).await;
        let pr = f.store.task_pr(f.task.id).await.unwrap().unwrap();
        let snap = snapshot(serde_json::json!([]));
        let failing = event(
            &f,
            TaskEventKind::CiChanged,
            serde_json::json!({"state": "failing", "head_sha": HEAD, "number": 9}),
        );
        let mut old = note("CI failing on PR #9", T0);
        old.body =
            "CI failing on PR #9: build\n\nChecks: https://github.com/acme/web/pull/9/checks"
                .into();
        let (calls, _, seeded) = backfill_then_run(
            &f,
            &pr,
            &snap,
            act(
                RuleId::CI_NOTE,
                ActionKind::NoteCiFailing { failing: vec![] },
            ),
            &[old],
            std::slice::from_ref(&failing),
        )
        .await;
        assert_eq!((calls, seeded), (0, 1));
    }
);

store_matrix!(
    backfill_does_not_take_a_released_stage_for_a_later_release,
    |store: Arc<dyn Store>| async move {
        // The task reached Released in v1; a later release v2 contains it too. The stage does not
        // prove the task joined v2, so the v2 send is not seeded as done.
        let f = fx(store).await;
        let pr = f.store.task_pr(f.task.id).await.unwrap().unwrap();
        let snap = snapshot(serde_json::json!([]));
        let released = axle::domain::TaskStageRow {
            task_id: f.task.id,
            stage: axle::domain::DeliveryStage::Released,
            reached_at: T0,
            implied: false,
            signal_id: None,
            detail: Some(serde_json::json!({ "version": "v1" })),
        };
        let (_, reason, seeded) = backfill_then_run_staged(
            &f,
            &pr,
            &snap,
            act(
                RuleId::RELEASE_STAGE,
                ActionKind::AdvanceReleased {
                    version: "v2".into(),
                    release: "release:2".into(),
                },
            ),
            &[],
            &[],
            &[released],
        )
        .await;
        assert_eq!(seeded, 0, "{reason}");
    }
);
