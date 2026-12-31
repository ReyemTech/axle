//! Automatic fleet follow-ups (plan `2026-12-21-fleets-2-run-queue-and-node.md` §13, PR 1b,
//! owner decision Q3): a review, CI or merge-queue follow-up on a task an ended fleet run's
//! session holds queues one `followup` run instead of a subtask; with no eligible node the
//! subtask path holds.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::delivery::engine::model::{CheckRollup, CheckState, PrSnapshot};
use axle::delivery::engine::project::Projector;
use axle::delivery::engine::review::Codex;
use axle::domain::{
    DeliveryStage, EnrollmentId, EnrollmentKind, EnrollmentPurpose, FleetRunId, SessionId, Task,
    TokenId,
};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::{
    ClaimOffer, FleetNode, FleetRun, HarnessOffer, HeartbeatReport, NewEnrollment, NewRun,
    NewToken, NodeStatus, RunFilter, RunFinish, RunPurpose, RunStatus, Store,
};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-21 12:00 UTC);
const PROJECT: &str = "github.com/acme/web";
const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// The `AXL_SECRET_KEY` vault API keys need.
fn key() -> axle::delivery::seal::SecretKey {
    axle::delivery::seal::SecretKey::from_base64("BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=")
        .unwrap()
}

struct Fx {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    delivery: Arc<DeliveryService>,
    tasks: Arc<TaskService>,
    node: FleetNode,
    task: Task,
    /// The first run, which claimed the task.
    run: FleetRun,
    harness: Resolved,
}

async fn resolve(store: &dyn Store, clock: &TestClock, host: &str, token: TokenId) -> Resolved {
    IdentityService::resolve(
        store,
        clock,
        IdentityInput {
            project_key: Some(PROJECT.into()),
            host: host.into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token,
            folder: None,
        },
    )
    .await
    .unwrap()
}

/// A task with PR #9 that a fleet run on node `macmini` (capacity `capacity`) claimed; the
/// run is still live.
async fn fx(store: Arc<dyn Store>, capacity: u32) -> Fx {
    let clock = Arc::new(TestClock::new(T0));
    let tasks = Arc::new(TaskService::new(
        store.clone(),
        clock.clone(),
        Duration::minutes(60),
        Duration::hours(2),
        Duration::seconds(90),
    ));
    let delivery =
        Arc::new(DeliveryService::new(store.clone(), clock.clone()).with_secret_key(key()));
    let creator = resolve(&*store, &clock, "mac", common::token(&*store).await).await;
    let project = creator.project.clone().unwrap();
    delivery
        .set_stages(&project, vec![DeliveryStage::InPr, DeliveryStage::Merged])
        .await
        .unwrap();
    let task = tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: project.id,
                title: "t".into(),
                requires_plan: Some(false),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    let node = node(&*store, &clock, "macmini", capacity).await;
    queue(&*store, &clock, &task).await;
    let (run, token) = claim(&*store, &clock, &node).await.expect("claimed");
    let harness = resolve(&*store, &clock, "macmini.f1", token).await;
    tasks.claim(&harness, task.id).await.unwrap();
    delivery
        .link_pr(Caller::Human, task.id, "https://github.com/acme/web/pull/9")
        .await
        .unwrap();
    Fx {
        store,
        clock,
        delivery,
        tasks,
        node,
        task,
        run,
        harness,
    }
}

async fn node(store: &dyn Store, clock: &TestClock, name: &str, capacity: u32) -> FleetNode {
    let secret = format!("secret-{name}-{}", uuid::Uuid::now_v7());
    let now = clock.now();
    store
        .insert_enrollment(&NewEnrollment {
            id: EnrollmentId::new(),
            kind: EnrollmentKind::Code,
            purpose: EnrollmentPurpose::Node,
            secret_hash: &secret,
            user_code_hash: None,
            label: "node",
            host: "",
            requester_ip: None,
            now,
            expires_at: now + Duration::minutes(15),
        })
        .await
        .unwrap();
    let token = TokenId::new();
    let hash = format!("node-hash-{token}");
    store
        .consume_code(
            &secret,
            name,
            now,
            &NewToken {
                id: token,
                hash: &hash,
                purpose: EnrollmentPurpose::Node,
            },
        )
        .await
        .unwrap()
        .expect("the node code redeems");
    let node = store.fleet_node_by_token(token).await.unwrap().unwrap();
    beat(store, &node, capacity, now).await;
    node
}

/// The node's heartbeat: `claude-code` signed in, no runs reported.
async fn beat(store: &dyn Store, node: &FleetNode, capacity: u32, now: OffsetDateTime) {
    beat_at(store, node, capacity, now, "9.9.9", "ok").await;
}

/// `beat`, reporting `claude-code` at `version` with sign-in state `login`.
async fn beat_at(
    store: &dyn Store,
    node: &FleetNode,
    capacity: u32,
    now: OffsetDateTime,
    version: &str,
    login: &str,
) {
    store
        .fleet_heartbeat(
            node.id,
            &HeartbeatReport {
                harnesses: vec![HarnessOffer {
                    name: "claude-code".into(),
                    version: version.into(),
                    login: login.into(),
                    account_ref: None,
                }],
                capacity,
                labels: Vec::new(),
                active: Vec::new(),
                version: "0.3.0".into(),
                os: "macos".into(),
                arch: "aarch64".into(),
                permission_profile: "sandboxed".into(),
                drain: None,
                now,
            },
        )
        .await
        .unwrap()
        .unwrap();
}

async fn queue(store: &dyn Store, clock: &TestClock, task: &Task) -> FleetRun {
    store
        .fleet_queue_run(&NewRun {
            id: FleetRunId::new(),
            task: task.id,
            harness: "claude-code".into(),
            purpose: RunPurpose::Work,
            requested_by: "human".into(),
            reason: "manual".into(),
            max_runtime_minutes: 60,
            max_retries: 1,
            require_node: None,
            require_labels: Vec::new(),
            now: clock.now(),
            max_live: None,
            unreserved_only: false,
        })
        .await
        .unwrap()
        .expect("queued")
}

async fn claim(
    store: &dyn Store,
    clock: &TestClock,
    node: &FleetNode,
) -> Option<(FleetRun, TokenId)> {
    let token = TokenId::new();
    let run = store
        .fleet_claim(
            node.id,
            &ClaimOffer {
                harnesses: vec!["claude-code".into()],
                token_id: token,
                token_hash: format!("run-hash-{token}"),
                now: clock.now(),
                max_running: None,
                held_autonomy: Vec::new(),
            },
        )
        .await
        .unwrap()?;
    Some((run, token))
}

fn failing() -> PrSnapshot {
    let mut s: PrSnapshot = serde_json::from_value(serde_json::json!({
        "repo": {"forge": "github", "host": "github.com", "path": "acme/web"},
        "change": {
            "number": 9, "state": "open", "draft": false, "title": "Add thing",
            "author": {"login": "octo", "bot": false},
            "source_branch": "feat/x", "target_branch": "main", "default_branch": "main",
            "head_sha": HEAD, "base_sha": "base", "mergeable": true,
            "merge_state": "clean", "commits": [], "commits_complete": true, "files": [],
            "files_complete": true, "patch_hash": null, "merge_commit_sha": null,
            "merged_at": null, "merge_method": null
        },
        "checks": {"rollup": "none", "items": [], "complete": true},
        "reviews": {"items": []},
        "threads": {"items": [], "complete": true},
        "conversation": {"comments": [], "complete": true},
        "taken_at": "2026-12-21T12:00:00Z",
        "observed_with": "env:AXL_GITHUB_TOKEN"
    }))
    .unwrap();
    // A same-repository PR, as current snapshots say.
    s.change.cross_repository = Some(false);
    s.checks.rollup = CheckRollup::Failing;
    s.checks.items = vec![axle::delivery::engine::model::Check {
        name: "test".into(),
        source: None,
        state: CheckState::Failing,
        required: false,
        url: None,
    }];
    s
}

impl Fx {
    /// Projects the failing PR, its CI note sent first as the rule pass does.
    async fn project_failing(&self) {
        self.project(failing()).await;
    }

    /// Projects `s` (PR #9 failing CI), its CI note sent first as the rule pass does.
    async fn project(&self, s: PrSnapshot) {
        let key = s.key();
        let idem = format!("ci_note:github.com/acme/web#9@{HEAD}:task:{}", self.task.id);
        self.store
            .record_engine_action(&axle::store::EngineActionWrite {
                key: &key,
                head_sha: HEAD,
                rule: "ci_note",
                task_id: Some(self.task.id.as_uuid()),
                decision: axle::store::DecisionKind::Action,
                action_kind: Some("note_ci_failing"),
                idempotency_key: Some(&idem),
                reason: "CI failing",
                mode: axle::store::ActionMode::Live,
                outcome: axle::store::ActionOutcome::Done,
                error_class: None,
                credential: None,
                detail: &serde_json::json!({}),
                source: None,
                now: self.clock.now(),
            })
            .await
            .unwrap();
        Projector::new(self.delivery.clone(), Arc::new(Codex))
            .with_tasks(self.tasks.clone())
            .project(&s, None)
            .await
            .unwrap();
    }

    async fn end_run(&self) {
        self.store
            .fleet_finish(
                self.run.id,
                self.run.lease_epoch,
                &RunFinish {
                    exit_code: 0,
                    summary: None,
                    branch: Some("feat/x".into()),
                    head_sha: None,
                    error: None,
                    log_tail: None,
                    auth_failed: false,
                    now: self.clock.now(),
                },
            )
            .await
            .unwrap()
            .expect("ended");
    }

    async fn runs(&self) -> Vec<FleetRun> {
        self.store
            .fleet_runs(&RunFilter {
                task: Some(self.task.id),
                live_only: false,
                unsettled: false,
                ended_only: false,
                limit: 50,
            })
            .await
            .unwrap()
    }

    async fn followup_runs(&self) -> Vec<FleetRun> {
        self.runs()
            .await
            .into_iter()
            .filter(|r| r.purpose == RunPurpose::Followup)
            .collect()
    }

    /// The CI round's mark detail on PR #9.
    async fn round(&self) -> serde_json::Value {
        self.store
            .engine_marks(&failing().key())
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.rule == "pr_followup:ci" && m.head_sha == "round:1")
            .expect("a CI round")
            .detail
    }
}

store_matrix!(
    an_ended_runs_ci_followup_queues_one_fleet_run,
    |store| async move {
        let f = fx(store, 1).await;
        f.end_run().await;
        f.project_failing().await;
        let runs = f.followup_runs().await;
        assert_eq!(runs.len(), 1, "one follow-up run");
        assert_eq!(runs[0].status, RunStatus::Queued);
        assert_eq!(runs[0].reason, "followup");
        assert_eq!(runs[0].harness, "claude-code");
        let round = f.round().await;
        assert_eq!(round["run"].as_str(), Some(runs[0].id.to_string().as_str()));
        assert!(round["task"].is_null(), "no subtask for a fleet round");
        assert!(f.round().await["task"].is_null(), "no subtask");

        // Repeated passes, the follow-up run live or ended, dispatch nothing more.
        f.project_failing().await;
        let (run, _) = claim(&*f.store, &f.clock, &f.node).await.unwrap();
        assert_eq!(run.id, runs[0].id);
        f.project_failing().await;
        assert_eq!(f.followup_runs().await.len(), 1, "once per round");
        assert!(f.round().await["task"].is_null(), "no subtask");
    }
);

store_matrix!(
    a_round_its_run_left_unserved_goes_the_subtask_path,
    |store| async move {
        let f = fx(store, 1).await;
        f.project_failing().await;
        f.tasks
            .record_push(&f.harness, "/w/x", "feat/x", HEAD, false, false, None, None)
            .await
            .unwrap();
        f.end_run().await;
        f.project_failing().await;
        let runs = f.followup_runs().await;
        assert_eq!(runs.len(), 1);
        // The human cancels it before it starts.
        f.store
            .fleet_cancel(runs[0].id, "human", f.clock.now())
            .await
            .unwrap()
            .unwrap();
        f.clock.advance(Duration::minutes(30));
        beat(&*f.store, &f.node, 1, f.clock.now()).await;
        f.project_failing().await;
        assert_eq!(f.followup_runs().await.len(), 1, "never a second fleet run");
        let round = f.round().await;
        assert!(round["task"].is_string(), "the subtask, as without a fleet");
        f.project_failing().await;
        assert_eq!(f.followup_runs().await.len(), 1);
    }
);

store_matrix!(
    a_round_opened_while_the_run_is_live_waits_for_it_to_end,
    |store| async move {
        let f = fx(store, 1).await;
        f.project_failing().await;
        assert!(f.followup_runs().await.is_empty(), "the run is still live");
        let round = f.round().await;
        assert!(round["run"].is_null() && round["task"].is_null());
        // Past the owner grace, the round still waits for the run instead of a subtask.
        f.clock.advance(Duration::minutes(30));
        f.project_failing().await;
        assert!(f.round().await["task"].is_null(), "no subtask");
        assert!(f.followup_runs().await.is_empty());

        f.end_run().await;
        beat(&*f.store, &f.node, 1, f.clock.now()).await;
        f.project_failing().await;
        let runs = f.followup_runs().await;
        assert_eq!(runs.len(), 1, "the pending round is dispatched once");
        assert_eq!(
            f.round().await["run"].as_str(),
            Some(runs[0].id.to_string().as_str())
        );
    }
);

store_matrix!(
    a_full_node_leaves_the_followup_run_queued,
    |store| async move {
        let f = fx(store, 1).await;
        f.end_run().await;
        // Another task's run takes the node's one slot.
        let other = f
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: f.task.project_id,
                    title: "other".into(),
                    requires_plan: Some(false),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        queue(&*f.store, &f.clock, &other).await;
        let (busy, _) = claim(&*f.store, &f.clock, &f.node).await.unwrap();
        assert_eq!(busy.task_id, other.id);

        f.project_failing().await;
        let runs = f.followup_runs().await;
        assert_eq!(runs.len(), 1);
        assert!(
            claim(&*f.store, &f.clock, &f.node).await.is_none(),
            "the node is at capacity"
        );
        assert_eq!(f.followup_runs().await[0].status, RunStatus::Queued);
    }
);

store_matrix!(
    with_no_eligible_node_the_subtask_path_holds,
    |store| async move {
        let f = fx(store, 1).await;
        // Observed while the run is live: the round opens and waits for it.
        f.project_failing().await;
        // The run pushed everything before it ended.
        f.tasks
            .record_push(&f.harness, "/w/x", "feat/x", HEAD, false, false, None, None)
            .await
            .unwrap();
        f.end_run().await;
        assert!(
            f.store
                .fleet_set_node_status(f.node.id, NodeStatus::Removed, f.clock.now())
                .await
                .unwrap()
        );
        // The ended session went quiet long past the grace.
        f.clock.advance(Duration::minutes(30));
        f.project_failing().await;
        assert!(f.followup_runs().await.is_empty(), "no run without a node");
        let round = f.round().await;
        assert!(round["run"].is_null());
        let sub: uuid::Uuid = round["task"]
            .as_str()
            .expect("the follow-up subtask, as before")
            .parse()
            .unwrap();
        let sub = f.store.get_task(sub.into()).await.unwrap().unwrap();
        assert_eq!(sub.title, "Fix CI on PR #9");
    }
);

store_matrix!(
    a_selector_no_node_matches_keeps_the_subtask_path,
    |store| async move {
        let f = fx(store, 1).await;
        // Observed while the run is live: the round opens and waits for it.
        f.project_failing().await;
        f.tasks
            .record_push(&f.harness, "/w/x", "feat/x", HEAD, false, false, None, None)
            .await
            .unwrap();
        f.end_run().await;
        // The only node still offers the harness, but lacks the label the project needs.
        axle::service::settings::set(
            &*f.store,
            f.clock.now(),
            axle::settings::SettingScope::Project(f.task.project_id),
            "fleet.labels",
            &serde_json::json!(["gpu"]),
        )
        .await
        .unwrap();
        f.clock.advance(Duration::minutes(30));
        beat(&*f.store, &f.node, 1, f.clock.now()).await;
        f.project_failing().await;
        assert!(
            f.followup_runs().await.is_empty(),
            "no run no node can claim"
        );
        let round = f.round().await;
        assert!(round["run"].is_null());
        assert!(
            round["task"].is_string(),
            "the follow-up subtask, as without a fleet"
        );
    }
);

store_matrix!(an_offline_node_gets_no_followup_run, |store| async move {
    let f = fx(store, 1).await;
    f.end_run().await;
    // The node stopped heartbeating without being drained or removed.
    f.clock.advance(Duration::minutes(30));
    f.project_failing().await;
    // The subtask path decides instead (here: nothing, as no push makes it handoff-ready).
    assert!(f.followup_runs().await.is_empty());
});

store_matrix!(
    a_run_already_running_is_not_given_a_new_round,
    |store| async move {
        let f = fx(store, 1).await;
        f.end_run().await;
        // Run on fleet by hand: its harness is running before the round opens.
        let mut by_hand = queue_run(&*f.store, &f.clock, &f.task).await;
        let (claimed, token) = claim(&*f.store, &f.clock, &f.node).await.unwrap();
        assert_eq!(claimed.id, by_hand.id);
        resolve(&*f.store, &f.clock, "macmini.f1", token).await;
        by_hand = f.store.fleet_run(by_hand.id).await.unwrap().unwrap();
        assert_eq!(by_hand.status, RunStatus::Running);

        f.project_failing().await;
        assert!(f.round().await["run"].is_null(), "the round waits");
        assert_eq!(f.followup_runs().await.len(), 1, "only the run by hand");

        // It ended without taking the task: the round now gets a run of its own.
        f.store
            .fleet_finish(
                by_hand.id,
                by_hand.lease_epoch,
                &RunFinish {
                    exit_code: 0,
                    summary: None,
                    branch: None,
                    head_sha: None,
                    error: None,
                    log_tail: None,
                    auth_failed: false,
                    now: f.clock.now(),
                },
            )
            .await
            .unwrap()
            .unwrap();
        f.project_failing().await;
        let runs = f.followup_runs().await;
        assert_eq!(runs.len(), 2);
        let newest = runs.iter().find(|r| r.id != by_hand.id).unwrap();
        assert_eq!(
            f.round().await["run"].as_str(),
            Some(newest.id.to_string().as_str())
        );
    }
);

/// A `followup` run queued by hand (**Run on fleet** on a held task).
async fn queue_run(store: &dyn Store, clock: &TestClock, task: &Task) -> FleetRun {
    store
        .fleet_queue_run(&NewRun {
            id: FleetRunId::new(),
            task: task.id,
            harness: "claude-code".into(),
            purpose: RunPurpose::Followup,
            requested_by: "human".into(),
            reason: "manual".into(),
            max_runtime_minutes: 60,
            max_retries: 1,
            require_node: None,
            require_labels: Vec::new(),
            now: clock.now(),
            max_live: None,
            unreserved_only: false,
        })
        .await
        .unwrap()
        .expect("queued")
}

store_matrix!(
    an_outdated_harness_is_no_eligible_node,
    |store| async move {
        let f = fx(store, 1).await;
        f.project_failing().await;
        f.tasks
            .record_push(&f.harness, "/w/x", "feat/x", HEAD, false, false, None, None)
            .await
            .unwrap();
        f.end_run().await;
        f.clock.advance(Duration::minutes(30));
        // The only node is online and signed in, but below `MIN_VERSIONS`: it could never
        // claim the run, so the round takes the subtask path.
        beat_at(&*f.store, &f.node, 1, f.clock.now(), "1.0.0", "ok").await;
        f.project_failing().await;
        assert!(
            f.followup_runs().await.is_empty(),
            "no run an outdated node cannot claim"
        );
        let round = f.round().await;
        assert!(round["run"].is_null());
        assert!(
            round["task"].is_string(),
            "the follow-up subtask, as without a fleet"
        );
    }
);

store_matrix!(
    a_round_with_an_unrecorded_subtask_stays_on_the_subtask_path,
    |store| async move {
        let f = fx(store, 1).await;
        // The round opens while the run is live and waits for it.
        f.project_failing().await;
        f.tasks
            .record_push(&f.harness, "/w/x", "feat/x", HEAD, false, false, None, None)
            .await
            .unwrap();
        f.end_run().await;
        f.clock.advance(Duration::minutes(30));
        // An earlier pass created the round's subtask, then died before recording it.
        let k = failing().key();
        let tag = format!(
            "Axle follow-up round: {}/{}#{} pr_followup:ci round:1",
            k.host, k.repo_path, k.number
        );
        let sub = f
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: f.task.project_id,
                    parent_id: Some(f.task.id),
                    title: "Fix CI on PR #9".into(),
                    body: format!("Fix CI.\n\n{tag}"),
                    requires_plan: Some(false),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        // An eligible node is back: the round still adopts its subtask, not a fleet run.
        beat(&*f.store, &f.node, 1, f.clock.now()).await;
        f.project_failing().await;
        assert!(
            f.followup_runs().await.is_empty(),
            "no fleet run for a round with a subtask"
        );
        let round = f.round().await;
        assert!(round["run"].is_null());
        assert_eq!(round["task"].as_str(), Some(sub.id.to_string().as_str()));
    }
);

store_matrix!(
    an_unknown_fork_status_needs_the_owners_push,
    |store| async move {
        let f = fx(store, 1).await;
        f.end_run().await;
        // An older snapshot that does not say whether the PR is from a fork.
        let mut unknown = failing();
        unknown.change.cross_repository = None;
        f.project(unknown.clone()).await;
        assert!(
            f.followup_runs().await.is_empty(),
            "no fleet run without proof the PR head is the run's own push"
        );
        // With the run's push matching the PR head, the round goes to the fleet.
        f.tasks
            .record_push(&f.harness, "/w/x", "feat/x", HEAD, false, false, None, None)
            .await
            .unwrap();
        f.project(unknown).await;
        assert_eq!(f.followup_runs().await.len(), 1);
    }
);

store_matrix!(
    a_signed_out_node_offers_a_followup_only_on_a_vault_key,
    |store| async move {
        let f = fx(store, 1).await;
        f.project_failing().await;
        f.tasks
            .record_push(&f.harness, "/w/x", "feat/x", HEAD, false, false, None, None)
            .await
            .unwrap();
        f.end_run().await;
        f.clock.advance(Duration::minutes(30));
        // Signed out with no vault key: the node could never claim it, so no fleet run.
        beat_at(&*f.store, &f.node, 1, f.clock.now(), "9.9.9", "needs_login").await;
        assert!(
            !axle::service::fleet::followup_offered(
                &*f.store,
                &f.task,
                "claude-code",
                f.clock.now(),
                Some(&key()),
            )
            .await
            .unwrap()
        );
        // A key bound to this node lets it run signed out: the round gets a fleet run.
        common::bind_vault_key(&*f.store, Some(f.node.id), f.clock.now()).await;
        f.project_failing().await;
        let runs = f.followup_runs().await;
        assert_eq!(runs.len(), 1, "a follow-up run on the vault key");
        assert!(f.round().await["task"].is_null(), "no subtask");
    }
);

store_matrix!(
    no_secret_key_offers_no_followup_on_a_vault_key,
    |store| async move {
        let f = fx(store, 1).await;
        // A server without `AXL_SECRET_KEY` could not open the key for the run.
        let f = Fx {
            delivery: Arc::new(DeliveryService::new(f.store.clone(), f.clock.clone())),
            ..f
        };
        f.project_failing().await;
        f.tasks
            .record_push(&f.harness, "/w/x", "feat/x", HEAD, false, false, None, None)
            .await
            .unwrap();
        f.end_run().await;
        f.clock.advance(Duration::minutes(30));
        beat_at(&*f.store, &f.node, 1, f.clock.now(), "9.9.9", "needs_login").await;
        common::bind_vault_key(&*f.store, Some(f.node.id), f.clock.now()).await;
        assert!(
            !axle::service::fleet::followup_offered(
                &*f.store,
                &f.task,
                "claude-code",
                f.clock.now(),
                None,
            )
            .await
            .unwrap()
        );
        f.project_failing().await;
        assert!(f.followup_runs().await.is_empty(), "no fleet run");
    }
);
