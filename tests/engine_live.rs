//! The engine's live executor, per rule: every built-in rule is performed once (claimed in
//! the send ledger first) and recorded as `live`, whatever `delivery.engine_rules` says; an
//! embedder's rule is recorded in shadow until it is set to `engine`. Also backoff with a
//! named error class, one failure not stopping the others, and taking over a lost attempt.

use crate::common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axle::clock::TestClock;
use axle::delivery::engine::decide::{Action, ActionKind, Decision, RuleId};
use axle::delivery::engine::execute::{Executor, LivePr, PrDecisions, send_key};
use axle::delivery::engine::model::PrSnapshot;
use axle::delivery::engine::owners::{BUILTIN_RULES, Owner, owner};
use axle::delivery::engine::perform::{PerformTarget, Performed, Performer};
use axle::domain::{SessionId, Task, TaskPr};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::settings::SettingScope;
use axle::store::{
    ActionMode, ActionOutcome, EngineActionFilter, EngineSendClaim, PrKey, SendClaim, Store,
};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);
const CUSTOM: &str = "acme.ping";

/// Records each perform; `fail` maps a rule to the failure it returns.
#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<(String, Option<OffsetDateTime>)>>,
    fail: Mutex<HashMap<String, Performed>>,
    /// While performing, a later attempt takes this send key over in this store.
    takeover: Mutex<Option<(Arc<dyn Store>, String)>>,
}

#[async_trait]
impl Performer for Fake {
    async fn perform(&self, a: &Action, t: &PerformTarget<'_>) -> Performed {
        self.calls
            .lock()
            .unwrap()
            .push((a.rule.as_str().to_string(), t.resumed_from));
        let takeover = self.takeover.lock().unwrap().take();
        if let Some((store, key)) = takeover {
            let c = store
                .claim_engine_send(&EngineSendClaim {
                    key: t.key,
                    head_sha: t.head_sha,
                    rule: a.rule.as_str(),
                    action_kind: a.kind.word(),
                    task_id: None,
                    send_key: &key,
                    lease: axle::delivery::engine::execute::SEND_LEASE,
                    max_attempts: 6,
                    now: T0 + Duration::minutes(5),
                })
                .await
                .unwrap();
            assert!(matches!(c, SendClaim::Claimed { attempt: 2, .. }), "{c:?}");
        }
        self.fail
            .lock()
            .unwrap()
            .get(a.rule.as_str())
            .cloned()
            .unwrap_or_else(|| Performed::Sent(format!("did {}", a.kind.word())))
    }
}

impl Fake {
    fn count(&self, rule: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(r, _)| r == rule)
            .count()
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

fn kind(rule: &str) -> ActionKind {
    match rule {
        "ci_note" => ActionKind::NoteCiFailing {
            failing: vec!["lint".into()],
        },
        "findings_note" => ActionKind::NoteFindings {
            items: 1,
            changes_requested: false,
        },
        "review_round" => ActionKind::RequestReview {
            service: "codex",
            round: 2,
            counted: true,
        },
        "stack_retarget" => ActionKind::RetargetPr {
            parent: 8,
            base: "main".into(),
        },
        "conflict_note" => ActionKind::NoteConflict {
            base: "main".into(),
            parent: None,
        },
        "auto_complete" => ActionKind::CompleteClean {
            prs: vec![9],
            heads: vec!["aaaaaaaa1".into()],
            repos: vec!["acme/web".into()],
        },
        "stage_merged" => ActionKind::AdvanceMerged {
            sha: Some("abc".into()),
        },
        "release_stage" => ActionKind::AdvanceReleased {
            version: "v1".into(),
            release: "release:1".into(),
        },
        "deploy_stage" => ActionKind::AdvanceDeployed {
            environment: "prod".into(),
            deployment: "deployment:1".into(),
        },
        "dequeue_note" => ActionKind::NoteDequeued {
            reason: Some("CI_FAILURE".into()),
            at: T0,
            failed_lower_pr: None,
            failed_jobs: vec![],
            failed_test: None,
            run_url: None,
        },
        _ => ActionKind::Custom {
            kind: CUSTOM.into(),
            payload: serde_json::json!({}),
        },
    }
}

fn performer_rules() -> Vec<&'static str> {
    // Label reconciliation runs through its dedicated handler, not this suite's generic
    // Performer fake. Its execution and permission behavior is covered in engine_labels.
    BUILTIN_RULES
        .iter()
        .copied()
        .filter(|rule| *rule != "pr_labels")
        .collect()
}

fn rules() -> Vec<&'static str> {
    performer_rules().into_iter().chain([CUSTOM]).collect()
}

fn decisions() -> Vec<Decision> {
    rules()
        .into_iter()
        .map(|r| {
            Decision::Act(Action {
                rule: RuleId(r),
                kind: kind(r),
                idempotency_key: format!("{r}:github.com/acme/web#9@aaa"),
                reason: format!("{r} is due"),
            })
        })
        .collect()
}

struct Fx {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    task: Task,
    pr: TaskPr,
    snap: PrSnapshot,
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
    delivery
        .link_pr(Caller::Human, t.id, "https://github.com/acme/web/pull/9")
        .await
        .unwrap();
    let task = store.get_task(t.id).await.unwrap().unwrap();
    let pr = store.task_pr(t.id).await.unwrap().unwrap();
    let snap: PrSnapshot = serde_json::from_value(serde_json::json!({
        "repo": {"forge": "github", "host": "github.com", "path": "acme/web"},
        "change": {
            "number": 9, "state": "open", "draft": false, "title": "t",
            "author": {"login": "octo", "bot": false},
            "source_branch": "feat", "target_branch": "main", "default_branch": "main",
            "head_sha": "aaa", "base_sha": "base", "mergeable": true,
            "merge_state": "clean", "commits": [], "commits_complete": true, "files": [],
            "files_complete": true, "patch_hash": null, "merge_commit_sha": null,
            "merged_at": null, "merge_method": null
        },
        "checks": {"rollup": "passing", "complete": true, "items": []},
        "reviews": {"items": []},
        "threads": {"items": [], "complete": true},
        "conversation": {"comments": [], "complete": true},
        "taken_at": "2026-12-09T09:00:00Z",
        "observed_with": "env:AXL_GITHUB_TOKEN"
    }))
    .unwrap();
    Fx {
        store,
        clock,
        task,
        pr,
        snap,
    }
}

impl Fx {
    async fn set(&self, owner: &str) {
        let map: serde_json::Map<String, serde_json::Value> = rules()
            .into_iter()
            .map(|r| (r.to_string(), serde_json::json!(owner)))
            .collect();
        axle::service::settings::set(
            &*self.store,
            T0,
            SettingScope::Project(self.task.project_id),
            "delivery.engine_rules",
            &serde_json::Value::Object(map),
        )
        .await
        .unwrap();
    }

    /// One pass: owners from the settings (`owners::owner`), then the executor.
    async fn pass(&self, ex: &Executor) {
        let e = axle::service::settings::effective(&*self.store, Some(self.task.project_id))
            .await
            .unwrap();
        let owners: HashMap<String, Owner> = rules()
            .into_iter()
            .map(|r| (r.to_string(), owner(&e, r)))
            .collect();
        let k = key();
        let ds = decisions();
        let live = LivePr {
            project: self.task.project_id,
            owners: &owners,
            task: &self.task,
            pr: &self.pr,
            snapshot: &self.snap,
            review_max_rounds: 5,
            merge_queue_attempts: 3,
        };
        ex.run(
            &PrDecisions {
                key: &k,
                head_sha: "aaa",
                task_id: Some(self.task.id.as_uuid()),
                credential: None,
                decisions: &ds,
                snapshot_taken_at: None,
                source: None,
            },
            Some(&live),
            axle::clock::Clock::now(&*self.clock),
        )
        .await
        .unwrap();
    }

    async fn newest(&self, rule: &str) -> axle::store::EngineAction {
        self.store
            .list_engine_actions(&EngineActionFilter {
                rule: Some(rule.into()),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
    }
}

store_matrix!(
    executor_per_rule_owners,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let fake = Arc::new(Fake::default());
        let ex = Executor::shadow(f.store.clone()).live(fake.clone());

        // Default: every generic Performer rule is performed once and recorded live; the
        // label rule uses its dedicated handler and the embedder's rule is recorded in shadow.
        f.pass(&ex).await;
        f.pass(&ex).await;
        for r in performer_rules() {
            assert_eq!(fake.count(r), 1, "{r}");
            let row = f.newest(r).await;
            assert_eq!(row.mode, ActionMode::Live, "{r}");
            assert_eq!(row.outcome, ActionOutcome::Skipped, "{r}: the repeat");
            assert!(
                row.reason.starts_with("already done"),
                "{r}: {}",
                row.reason
            );
        }
        assert_eq!(fake.count(CUSTOM), 0);
        let row = f.newest(CUSTOM).await;
        assert_eq!(
            (row.mode, row.outcome),
            (ActionMode::Shadow, ActionOutcome::Skipped)
        );
        let rows = f
            .store
            .list_engine_actions(&EngineActionFilter {
                outcome: Some(ActionOutcome::Done),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(rows.len(), performer_rules().len());

        // A pre-DE 8/8 `poller` (or `shadow`) for a built-in rule is ignored.
        f.set("poller").await;
        f.clock.advance(Duration::minutes(1));
        f.pass(&ex).await;
        for r in performer_rules() {
            assert_eq!(f.newest(r).await.mode, ActionMode::Live, "{r}");
        }

        // The embedder's rule set to `engine` is performed.
        f.set("engine").await;
        f.pass(&ex).await;
        assert_eq!(fake.count(CUSTOM), 1);
        assert_eq!(f.newest(CUSTOM).await.mode, ActionMode::Live);
    }
);

store_matrix!(
    executor_failure_backs_off_and_names_the_class,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let fake = Arc::new(Fake::default());
        fake.fail.lock().unwrap().insert(
            "review_round".into(),
            Performed::Failed {
                class: "installation_suspended".into(),
                message: "the GitHub App installation 7 (acme) is suspended".into(),
                retry: true,
            },
        );
        fake.fail.lock().unwrap().insert(
            "stack_retarget".into(),
            Performed::Failed {
                class: "not_found".into(),
                message: "GitHub: no access to the repository".into(),
                retry: false,
            },
        );
        let ex = Executor::shadow(f.store.clone()).live(fake.clone());
        f.set("engine").await;
        f.pass(&ex).await;
        // One failure does not stop the others.
        assert_eq!(fake.count("ci_note"), 1);
        assert_eq!(fake.count("deploy_stage"), 1);
        let row = f.newest("review_round").await;
        assert_eq!(row.outcome, ActionOutcome::Failed);
        assert_eq!(row.error_class.as_deref(), Some("installation_suspended"));
        assert!(row.reason.contains("next attempt at"), "{}", row.reason);
        // Inside the backoff: not tried again.
        f.clock.advance(Duration::seconds(2));
        f.pass(&ex).await;
        assert_eq!(fake.count("review_round"), 1);
        // After it: tried again.
        f.clock.advance(Duration::minutes(1));
        f.pass(&ex).await;
        assert_eq!(fake.count("review_round"), 2);
        // The retry is told when the send was first claimed: the failed attempt's comment
        // may be on the PR though GitHub's answer was lost.
        let calls = fake.calls.lock().unwrap().clone();
        let tries: Vec<_> = calls.iter().filter(|(r, _)| r == "review_round").collect();
        assert_eq!(tries[0].1, None, "{calls:?}");
        assert_eq!(tries[1].1, Some(T0), "{calls:?}");
        // A failure not worth retrying is never tried again.
        f.clock.advance(Duration::hours(2));
        f.pass(&ex).await;
        assert_eq!(fake.count("stack_retarget"), 1);
        let row = f.newest("stack_retarget").await;
        assert_eq!(row.error_class.as_deref(), Some("not_found"));
    }
);

store_matrix!(
    executor_resumes_a_stale_send_without_resending,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let k = key();
        // An attempt claimed the CI note at T0 and the process died before finishing it.
        let sk = send_key("ci_note:github.com/acme/web#9@aaa");
        let c = f
            .store
            .claim_engine_send(&EngineSendClaim {
                key: &k,
                head_sha: "aaa",
                rule: "ci_note",
                action_kind: "note_ci_failing",
                task_id: Some(f.task.id.as_uuid()),
                send_key: &sk,
                lease: axle::delivery::engine::execute::SEND_LEASE,
                max_attempts: 6,
                now: T0,
            })
            .await
            .unwrap();
        assert!(matches!(c, SendClaim::Claimed { attempt: 1, .. }));
        let fake = Arc::new(Fake::default());
        let ex = Executor::shadow(f.store.clone()).live(fake.clone());
        f.set("engine").await;
        // Inside its lease: another attempt holds it.
        f.pass(&ex).await;
        assert_eq!(fake.count("ci_note"), 0);
        assert_eq!(f.newest("ci_note").await.outcome, ActionOutcome::Pending);
        // After it: taken over, and the performer learns when the lost attempt started.
        f.clock.advance(Duration::minutes(3));
        f.pass(&ex).await;
        let calls = fake.calls.lock().unwrap().clone();
        assert!(
            calls.contains(&("ci_note".to_string(), Some(T0))),
            "{calls:?}"
        );
    }
);

store_matrix!(
    executor_does_not_record_an_attempt_that_lost_its_claim,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let fake = Arc::new(Fake::default());
        let sk = send_key("ci_note:github.com/acme/web#9@aaa");
        *fake.takeover.lock().unwrap() = Some((f.store.clone(), sk.clone()));
        let ex = Executor::shadow(f.store.clone()).live(fake.clone());
        f.set("engine").await;
        f.pass(&ex).await;
        let row = f.newest("ci_note").await;
        assert_eq!(row.outcome, ActionOutcome::Pending, "{}", row.reason);
        assert!(row.reason.contains("lost its claim"), "{}", row.reason);
        // The ledger row is still the later attempt's.
        let send = f.store.engine_send(&sk).await.unwrap().unwrap();
        assert_eq!(
            (send.state, send.attempts),
            (axle::store::SendState::Sending, 2)
        );
    }
);

/// The PR-writing rules (`ActionKind::needs_open_pr`); the rest act on a merged PR too.
const PR_WRITERS: [&str; 6] = [
    "ci_note",
    "findings_note",
    "review_round",
    "stack_retarget",
    "conflict_note",
    "dequeue_note",
];

/// After a pass on the engine whose decisions came from a stale open snapshot: no PR-writing
/// action is performed or claimed in the ledger, each is recorded as a live skip naming
/// `why`, and the rules that act on a merged PR are performed as before.
async fn assert_no_pr_writes(f: &Fx, fake: &Fake, why: &str) {
    for r in rules() {
        let writer = PR_WRITERS.contains(&r);
        assert_eq!(fake.count(r), usize::from(!writer), "{r}");
        if writer {
            let row = f.newest(r).await;
            assert_eq!(
                (row.mode, row.outcome),
                (ActionMode::Live, ActionOutcome::Skipped),
                "{r}"
            );
            assert!(row.reason.contains(why), "{r}: {}", row.reason);
            let sk = send_key(&format!("{r}:github.com/acme/web#9@aaa"));
            assert!(f.store.engine_send(&sk).await.unwrap().is_none(), "{r}");
        }
    }
}

store_matrix!(
    executor_sends_nothing_to_a_pr_a_newer_snapshot_shows_merged,
    |store: Arc<dyn Store>| async move {
        // The decisions were made on the open snapshot taken at T0; the observer has since
        // stored one that shows the PR merged.
        let f = fx(store).await;
        let mut merged = f.snap.clone();
        merged.change.state = axle::delivery::engine::model::CrState::Merged;
        merged.taken_at = T0 + Duration::minutes(1);
        let k = merged.key();
        let json = merged.to_json();
        f.store
            .upsert_pr_snapshot(&axle::store::SnapshotWrite {
                key: &k,
                head_sha: &merged.change.head_sha,
                base_sha: &merged.change.base_sha,
                state: merged.change.state.as_str(),
                draft: false,
                ci: merged.checks.rollup.as_str(),
                merge_state: merged.change.merge_state.as_str(),
                patch_hash: None,
                snapshot: &json,
                credential: &merged.observed_with,
                taken_at: merged.taken_at,
            })
            .await
            .unwrap();
        let fake = Arc::new(Fake::default());
        let ex = Executor::shadow(f.store.clone()).live(fake.clone());
        f.set("engine").await;
        f.pass(&ex).await;
        assert_no_pr_writes(&f, &fake, "the PR is merged now (its newest snapshot)").await;
    }
);

store_matrix!(
    executor_sends_nothing_to_a_pr_axles_row_shows_closed,
    |store: Arc<dyn Store>| async move {
        // No newer snapshot, but Axle's PR row (written by the poller) shows it closed.
        let f = fx(store).await;
        f.store
            .update_pr_snapshot(
                &axle::store::PrSnapshot {
                    repo: "acme/web".into(),
                    number: 9,
                    state: axle::domain::PrState::Closed,
                    title: "t".into(),
                    head_ref: "feat".into(),
                    head_sha: "aaa".into(),
                    base_ref: "main".into(),
                    default_branch: Some("main".into()),
                    merged_at: None,
                    merge_commit_sha: None,
                    mergeable: None,
                    opened_at: None,
                },
                T0,
            )
            .await
            .unwrap();
        let fake = Arc::new(Fake::default());
        let ex = Executor::shadow(f.store.clone()).live(fake.clone());
        f.set("engine").await;
        f.pass(&ex).await;
        assert_no_pr_writes(&f, &fake, "the PR is closed now (Axle's PR row)").await;
    }
);
