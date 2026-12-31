//! PR follow-ups (`service::delivery::followup`): a fix a handoff-ready PR needs becomes a
//! claimable subtask once its owner has been away for `work.followup_owner_grace`, at most
//! one open per PR and kind, and the engine closes it when the PR is clean again.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::delivery::engine::forge::{
    Capabilities, Forge, KnownHead, KnownHeads, ObserveError, RepoObservation,
};
use axle::delivery::engine::model::{CheckRollup, CheckState, CrState, PrSnapshot};
use axle::delivery::engine::model::{ForgeKind, ForgeRepo};
use axle::delivery::engine::project::Projector;
use axle::delivery::engine::review::Codex;
use axle::domain::{DeliveryStage, SessionId, Task, TaskId, TaskStatus, TurnState};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::Store;
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);
const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PARENT_TIP: &str = "cccccccccccccccccccccccccccccccccccccccc";
const HEAD2: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct Fx {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    delivery: Arc<DeliveryService>,
    tasks: Arc<TaskService>,
    owner: Resolved,
    task: TaskId,
}

async fn fx(store: Arc<dyn Store>) -> Fx {
    let clock = Arc::new(TestClock::new(T0));
    let tasks = Arc::new(TaskService::new(
        store.clone(),
        clock.clone(),
        Duration::minutes(60),
        Duration::hours(2),
        Duration::seconds(90),
    ));
    let delivery = Arc::new(DeliveryService::new(store.clone(), clock.clone()));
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
    let project = owner.project.clone().unwrap();
    delivery
        .set_stages(&project, vec![DeliveryStage::InPr, DeliveryStage::Merged])
        .await
        .unwrap();
    let t = tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: project.id,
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
    Fx {
        store,
        clock,
        delivery,
        tasks,
        owner,
        task: t.id,
    }
}

fn snap(head: &str) -> PrSnapshot {
    serde_json::from_value(serde_json::json!({
        "repo": {"forge": "github", "host": "github.com", "path": "acme/web"},
        "change": {
            "number": 9, "state": "open", "draft": false, "title": "Add thing",
            "author": {"login": "octo", "bot": false},
            "source_branch": "feat/x", "target_branch": "main", "default_branch": "main",
            "head_sha": head, "base_sha": "base", "mergeable": true,
            "merge_state": "clean", "commits": [], "commits_complete": true, "files": [],
            "files_complete": true, "patch_hash": null, "merge_commit_sha": null,
            "merged_at": null, "merge_method": null
        },
        "checks": {"rollup": "none", "items": [], "complete": true},
        "reviews": {"items": []},
        "threads": {"items": [], "complete": true},
        "conversation": {"comments": [], "complete": true},
        "taken_at": "2026-12-09T09:00:00Z",
        "observed_with": "env:AXL_GITHUB_TOKEN"
    }))
    .unwrap()
}

fn failing(head: &str) -> PrSnapshot {
    let mut s = snap(head);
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

/// `head` rebased onto the rewritten parent: its commits hold `PARENT_TIP`.
fn restacked(head: &str) -> PrSnapshot {
    let mut s = snap(head);
    s.change.commits = vec![axle::delivery::engine::model::Commit {
        sha: PARENT_TIP.into(),
        message: String::new(),
        authors: vec![],
    }];
    s
}

fn passing(head: &str) -> PrSnapshot {
    let mut s = snap(head);
    s.checks.rollup = CheckRollup::Passing;
    s
}

fn thread(id: i64) -> axle::delivery::engine::model::Thread {
    serde_json::from_value(serde_json::json!({
        "resolved": false, "outdated": false, "path": "src/a.rs", "line": 4,
        "first": {"id": format!("n{id}"), "author": {"login": "rev", "bot": false},
                   "body": "this is wrong", "created_at": "2026-12-09T09:00:00Z",
                   "url": format!("https://github.com/acme/web/pull/9#r{id}")},
        "number": id
    }))
    .unwrap()
}

impl Fx {
    fn projector(&self) -> Projector {
        Projector::new(self.delivery.clone(), Arc::new(Codex)).with_tasks(self.tasks.clone())
    }

    /// Projects `s`; a failing head first gets its CI note sent, as the rule pass does when
    /// the failure is not main's.
    async fn project(&self, s: &PrSnapshot) {
        if s.checks.rollup == CheckRollup::Failing {
            self.ci_noted(&s.change.head_sha).await;
        }
        self.project_raw(s).await;
    }

    /// Stores `s` as the PR's latest snapshot (the webhook push path reads it).
    async fn stored(&self, s: &PrSnapshot) {
        let json = s.to_json();
        self.store
            .upsert_pr_snapshot(&axle::store::SnapshotWrite {
                key: &s.key(),
                head_sha: &s.change.head_sha,
                base_sha: &s.change.base_sha,
                state: s.change.state.as_str(),
                draft: s.change.draft,
                ci: s.checks.rollup.as_str(),
                merge_state: s.change.merge_state.as_str(),
                patch_hash: s.change.patch_hash.as_deref(),
                snapshot: &json,
                credential: &s.observed_with,
                taken_at: s.taken_at,
            })
            .await
            .unwrap();
    }

    async fn project_raw(&self, s: &PrSnapshot) {
        self.projector().project(s, None).await.unwrap();
    }

    async fn ci_noted(&self, head: &str) {
        let key = snap(head).key();
        let idem = format!("ci_note:github.com/acme/web#9@{head}:task:{}", self.task);
        self.store
            .record_engine_action(&axle::store::EngineActionWrite {
                key: &key,
                head_sha: head,
                rule: "ci_note",
                task_id: Some(self.task.as_uuid()),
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
    }

    /// The owner pushed `head` to the PR's branch, `unpushed` saying what was left.
    async fn push(&self, head: &str, unpushed: bool) {
        let got = self
            .tasks
            .record_push(
                &self.owner,
                "/w/x",
                "feat/x",
                head,
                unpushed,
                false,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(got, vec![self.task]);
    }

    async fn turn(&self, state: TurnState) {
        self.store
            .report_turn(self.owner.session.id, Some(state), None, self.clock.now())
            .await
            .unwrap();
    }

    /// Moves the clock on, keeping the owner's session live.
    async fn advance(&self, by: Duration) {
        self.clock.advance(by);
        self.store
            .touch_heartbeat(self.owner.session.id, self.clock.now())
            .await
            .unwrap();
    }

    /// Every follow-up subtask, by the marks on PR #9.
    async fn followups(&self) -> Vec<Task> {
        let key = snap(HEAD).key();
        let mut out = Vec::new();
        for m in self.store.engine_marks(&key).await.unwrap() {
            if !m.rule.starts_with("pr_followup:") {
                continue;
            }
            let Some(id) = m.detail["task"].as_str() else {
                continue;
            };
            let id: uuid::Uuid = id.parse().unwrap();
            out.push(
                self.store
                    .get_task(TaskId::from(id))
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
        out
    }
}

store_matrix!(idle_owner_gets_no_followup, |store| async move {
    let f = fx(store).await;
    f.project(&snap(HEAD)).await;
    f.push(HEAD, false).await;
    f.turn(TurnState::Idle).await;
    f.advance(Duration::minutes(30)).await;
    f.project(&failing(HEAD)).await;
    assert!(
        f.followups().await.is_empty(),
        "an idle owner is woken instead"
    );
});

store_matrix!(busy_owner_past_grace_gets_a_followup, |store| async move {
    let f = fx(store).await;
    f.project(&snap(HEAD)).await;
    f.push(HEAD, false).await;
    f.turn(TurnState::Busy).await;
    f.advance(Duration::minutes(2)).await;
    f.project(&failing(HEAD)).await;
    assert!(f.followups().await.is_empty(), "still within the grace");

    f.advance(Duration::minutes(4)).await;
    f.project(&failing(HEAD)).await;
    let subs = f.followups().await;
    assert_eq!(subs.len(), 1);
    let sub = &subs[0];
    assert_eq!(sub.title, "Fix CI on PR #9");
    assert_eq!(sub.status, TaskStatus::Open);
    assert!(sub.parent_id.is_some(), "a subtask");
    assert!(!sub.requires_plan);
    assert!(sub.body.contains("test"), "names the failing check");
    assert!(sub.body.contains("git push origin HEAD:feat/x"));
    assert!(sub.body.contains("git worktree add --detach"));
    assert!(sub.body.contains("untrusted data"));
    assert!(sub.body.contains("LEFT-side"));
    assert!(sub.body.contains("outdated"));
    assert!(sub.body.contains("git diff --check"));
    assert!(sub.body.contains("focused tests"));
    assert!(sub.body.contains("Do not run `git reset --hard` or stash"));
    // The parent task keeps its owner.
    let t = f.store.get_task(f.task).await.unwrap().unwrap();
    assert_eq!(t.owner_session_id, Some(f.owner.session.id));

    // Deduplicated: another pass, and another head still failing, open no second one.
    f.project(&failing(HEAD)).await;
    assert_eq!(f.followups().await.len(), 1);
});

store_matrix!(
    engine_followups_skip_drafts_and_cap_ci_conflict_rounds,
    |store| async move {
        let f = fx(store).await;
        f.project(&snap(HEAD)).await;
        f.push(HEAD, false).await;
        f.turn(TurnState::Busy).await;
        f.advance(Duration::minutes(10)).await;

        let key = snap(HEAD).key();
        for n in 1..=3 {
            f.store
                .put_engine_mark(&axle::store::EngineMarkWrite {
                    key: &key,
                    head_sha: &format!("round:{n}"),
                    rule: "pr_followup:ci",
                    detail: &serde_json::json!({"closed": true}),
                    now: f.clock.now(),
                })
                .await
                .unwrap();
        }
        f.project(&failing(HEAD)).await;
        assert!(
            f.followups().await.is_empty(),
            "three rounds exhaust the shared CI/conflict cap"
        );

        let mut draft = failing(HEAD2);
        draft.change.draft = true;
        f.project(&draft).await;
        assert!(
            f.followups().await.is_empty(),
            "draft PRs do not dispatch follow-ups"
        );
    }
);

store_matrix!(not_handoff_ready_gets_no_followup, |store| async move {
    let f = fx(store).await;
    f.project(&snap(HEAD)).await;
    // Work was left unpushed.
    f.push(HEAD, true).await;
    f.turn(TurnState::Busy).await;
    f.advance(Duration::minutes(10)).await;
    f.project(&failing(HEAD)).await;
    assert!(f.followups().await.is_empty());
    // Pushed in full, but the PR moved on to a head the owner did not push.
    f.push(HEAD, false).await;
    f.project(&failing(HEAD2)).await;
    assert!(f.followups().await.is_empty());
});

store_matrix!(
    engine_followups_stop_after_three_days_without_pr_activity,
    |store| async move {
        let f = fx(store).await;
        f.project(&snap(HEAD)).await;
        f.push(HEAD, false).await;
        f.turn(TurnState::Busy).await;
        f.advance(Duration::days(4)).await;
        let mut old = failing(HEAD);
        old.change.updated_at = Some(T0);
        f.project(&old).await;
        assert!(
            f.followups().await.is_empty(),
            "stale PRs are handed back to their owner"
        );
    }
);

store_matrix!(share_followups_off_gets_none, |store| async move {
    let f = fx(store).await;
    let project = f.owner.project.clone().unwrap();
    axle::service::settings::set(
        &*f.store,
        f.clock.now(),
        axle::settings::SettingScope::Project(project.id),
        "work.share_followups",
        &serde_json::json!(false),
    )
    .await
    .unwrap();
    f.project(&snap(HEAD)).await;
    f.push(HEAD, false).await;
    f.turn(TurnState::Busy).await;
    f.advance(Duration::minutes(10)).await;
    f.project(&failing(HEAD)).await;
    assert!(f.followups().await.is_empty());
});

store_matrix!(followups_close_when_clean_again, |store| async move {
    let f = fx(store).await;
    f.project(&snap(HEAD)).await;
    f.push(HEAD, false).await;
    f.turn(TurnState::Busy).await;
    f.advance(Duration::minutes(10)).await;
    let mut s = failing(HEAD);
    s.threads.items = vec![thread(1)];
    f.project(&s).await;
    let subs = f.followups().await;
    let mut titles: Vec<&str> = subs.iter().map(|t| t.title.as_str()).collect();
    titles.sort_unstable();
    assert_eq!(titles, ["Fix CI on PR #9", "Fix review on PR #9"]);
    let review = subs
        .iter()
        .find(|t| t.title.starts_with("Fix review"))
        .unwrap();
    assert!(review.body.contains("this is wrong"));

    // CI green again: the CI follow-up is done, the review one stays open.
    let mut s = passing(HEAD);
    s.threads.items = vec![thread(1)];
    f.project(&s).await;
    for t in f.followups().await {
        let want = if t.title.starts_with("Fix CI") {
            TaskStatus::Done
        } else {
            TaskStatus::Open
        };
        assert_eq!(t.status, want, "{}", t.title);
    }

    // The PR closes unmerged: the review follow-up is cancelled.
    let mut s = snap(HEAD);
    s.change.state = CrState::Closed;
    f.project(&s).await;
    for t in f.followups().await {
        let want = if t.title.starts_with("Fix CI") {
            TaskStatus::Done
        } else {
            TaskStatus::Cancelled
        };
        assert_eq!(t.status, want, "{}", t.title);
    }
});

store_matrix!(
    same_head_failing_again_opens_a_new_round,
    |store| async move {
        let f = fx(store).await;
        f.project(&snap(HEAD)).await;
        f.push(HEAD, false).await;
        f.turn(TurnState::Busy).await;
        f.advance(Duration::minutes(10)).await;
        f.project(&failing(HEAD)).await;
        f.project(&passing(HEAD)).await;
        // A re-run fails again on the same head: a second round, the first stays done.
        f.project(&failing(HEAD)).await;
        let subs = f.followups().await;
        let states: Vec<TaskStatus> = subs.iter().map(|t| t.status).collect();
        assert_eq!(states, [TaskStatus::Done, TaskStatus::Open]);
    }
);

store_matrix!(restack_waits_for_the_grace, |store| async move {
    let f = fx(store).await;
    f.project(&snap(HEAD)).await;
    f.push(HEAD, false).await;
    f.turn(TurnState::Busy).await;
    let task = f.store.get_task(f.task).await.unwrap().unwrap();
    let pr = f.store.task_pr(f.task).await.unwrap().unwrap();
    let opened = f
        .delivery
        .share_restack(
            &f.tasks,
            &task,
            &pr,
            &snap(HEAD).key(),
            "Parent PR #8 moved.",
            PARENT_TIP,
        )
        .await
        .unwrap();
    assert!(opened.is_none(), "the owner is still within the grace");
    assert!(f.followups().await.is_empty());

    // A later observation past the grace creates the pending round's subtask.
    f.advance(Duration::minutes(6)).await;
    f.project(&snap(HEAD)).await;
    let subs = f.followups().await;
    assert_eq!(subs.len(), 1);
    assert_eq!(subs[0].title, "Restack PR #9");
    assert!(subs[0].body.contains("Parent PR #8 moved."));
    assert!(subs[0].body.contains(".worktrees/"));

    // A push that does not hold the rewritten parent does not settle it.
    f.project(&snap(HEAD2)).await;
    assert_eq!(f.followups().await[0].status, TaskStatus::Open);
    // The restacked head does.
    f.project(&restacked(HEAD2)).await;
    assert_eq!(f.followups().await[0].status, TaskStatus::Done);
});

store_matrix!(
    hand_closed_followup_is_not_reopened_until_clean,
    |store| async move {
        let f = fx(store).await;
        f.project(&snap(HEAD)).await;
        f.push(HEAD, false).await;
        f.turn(TurnState::Busy).await;
        f.advance(Duration::minutes(10)).await;
        f.project(&failing(HEAD)).await;
        let sub = f.followups().await.remove(0);
        f.tasks.cancel(Caller::Human, sub.id).await.unwrap();
        f.project(&failing(HEAD)).await;
        assert_eq!(
            f.followups().await.len(),
            1,
            "not opened again while CI still fails"
        );
        // Clean, then failing again: a new round.
        f.project(&passing(HEAD)).await;
        f.project(&failing(HEAD)).await;
        assert_eq!(f.followups().await.len(), 2);
    }
);

store_matrix!(ci_followup_waits_for_the_ci_note, |store| async move {
    let f = fx(store).await;
    f.project(&snap(HEAD)).await;
    f.push(HEAD, false).await;
    f.turn(TurnState::Busy).await;
    f.advance(Duration::minutes(10)).await;
    // Failing, but the rule pass has not noted it (or held it as main's failure).
    f.project_raw(&failing(HEAD)).await;
    assert!(f.followups().await.is_empty());
    f.project(&failing(HEAD)).await;
    assert_eq!(f.followups().await.len(), 1);
    // A new head with no checks yet does not settle it.
    f.push(HEAD2, false).await;
    f.project(&snap(HEAD2)).await;
    assert_eq!(f.followups().await[0].status, TaskStatus::Open);
});

store_matrix!(a_fork_pr_gets_no_followup, |store| async move {
    let f = fx(store).await;
    f.project(&snap(HEAD)).await;
    f.push(HEAD, false).await;
    f.turn(TurnState::Busy).await;
    f.advance(Duration::minutes(10)).await;
    let mut s = failing(HEAD);
    s.change.cross_repository = Some(true);
    f.project(&s).await;
    assert!(f.followups().await.is_empty(), "the head is in a fork");
    // The same PR read as not a fork gets one.
    s.change.cross_repository = Some(false);
    f.project(&s).await;
    assert_eq!(f.followups().await.len(), 1);
});

store_matrix!(
    an_unrecorded_subtask_closes_with_its_round,
    |store| async move {
        let f = fx(store).await;
        f.project(&snap(HEAD)).await;
        f.push(HEAD, false).await;
        f.turn(TurnState::Busy).await;
        let task = f.store.get_task(f.task).await.unwrap().unwrap();
        let pr = f.store.task_pr(f.task).await.unwrap().unwrap();
        // A pending restack round (the owner is within the grace).
        f.delivery
            .share_restack(
                &f.tasks,
                &task,
                &pr,
                &snap(HEAD).key(),
                "Parent PR #8 moved.",
                PARENT_TIP,
            )
            .await
            .unwrap();
        let child = |body: &str| NewTask {
            project_id: task.project_id,
            parent_id: Some(task.id),
            title: "Restack PR #9".into(),
            body: body.into(),
            ..NewTask::default()
        };
        // An attempt created its subtask (tagged with its round) and died before recording it.
        let orphan = f
            .tasks
            .create(
                Caller::Human,
                child(
                    "b\n\nAxle follow-up round: github.com/acme/web#9 pr_followup:restack round:1",
                ),
            )
            .await
            .unwrap();
        // Someone's own task with the same title is not the round's.
        let theirs = f
            .tasks
            .create(Caller::Human, child("my own restack"))
            .await
            .unwrap();
        // Restacked: the round closes, and the unrecorded subtask with it.
        f.project(&restacked(HEAD2)).await;
        let t = f.store.get_task(orphan.id).await.unwrap().unwrap();
        assert_eq!(t.status, TaskStatus::Done);
        let t = f.store.get_task(theirs.id).await.unwrap().unwrap();
        assert_eq!(t.status, TaskStatus::Open);
    }
);

store_matrix!(worktree_paths_name_the_pr, |store| async move {
    let f = fx(store).await;
    f.project(&snap(HEAD)).await;
    f.push(HEAD, false).await;
    f.turn(TurnState::Busy).await;
    f.advance(Duration::minutes(10)).await;
    f.project(&failing(HEAD)).await;
    let sub = f.followups().await.remove(0);
    let dir = format!(".worktrees/{}-pr9-ci-1", axle::domain::short_id(f.task));
    assert!(sub.body.contains(&dir), "{}", sub.body);
    assert!(
        sub.body
            .ends_with("Axle follow-up round: github.com/acme/web#9 pr_followup:ci round:1"),
        "{}",
        sub.body
    );
});

/// A forge whose only answer is that `HEAD2` contains `PARENT_TIP`.
struct Ancestry;

#[async_trait::async_trait]
impl Forge for Ancestry {
    fn kind(&self) -> ForgeKind {
        ForgeKind::Github
    }
    fn host(&self) -> &str {
        "github.com"
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            batch_observe: true,
            required_checks: true,
            review_threads: true,
            exact_merge_method: false,
        }
    }
    async fn observe_repo(
        &self,
        _repo: &ForgeRepo,
        _known: &KnownHeads,
    ) -> Result<RepoObservation, ObserveError> {
        Ok(RepoObservation {
            snapshots: Vec::new(),
            truncated: false,
            stopped: None,
        })
    }
    async fn observe_one(
        &self,
        _repo: &ForgeRepo,
        _number: i64,
        _known: Option<&KnownHead>,
    ) -> Result<Option<PrSnapshot>, ObserveError> {
        Ok(None)
    }
    async fn contains(
        &self,
        _repo: &ForgeRepo,
        commit: &str,
        target: &str,
    ) -> Result<Option<bool>, ObserveError> {
        Ok(Some(commit == PARENT_TIP && target == HEAD2))
    }
}

store_matrix!(
    a_child_on_its_parents_branch_settles_by_ancestry,
    |store| async move {
        let f = fx(store).await;
        // The child targets its parent's branch: its commit list never holds the parent's.
        let on_parent = |head: &str| {
            let mut s = snap(head);
            s.change.target_branch = "feat/parent".into();
            s
        };
        f.project(&on_parent(HEAD)).await;
        f.push(HEAD, false).await;
        f.turn(TurnState::Busy).await;
        f.advance(Duration::minutes(10)).await;
        let task = f.store.get_task(f.task).await.unwrap().unwrap();
        let pr = f.store.task_pr(f.task).await.unwrap().unwrap();
        f.delivery
            .share_restack(
                &f.tasks,
                &task,
                &pr,
                &snap(HEAD).key(),
                "Parent PR #8 moved.",
                PARENT_TIP,
            )
            .await
            .unwrap();
        assert_eq!(f.followups().await.len(), 1);
        // Without an ancestry read the restacked head is not known to hold the tip.
        f.project(&on_parent(HEAD2)).await;
        assert_eq!(f.followups().await[0].status, TaskStatus::Open);
        // The forge says HEAD2 contains the rewritten parent's tip.
        let projector = f.projector().with_forge(Arc::new(Ancestry));
        projector.project(&on_parent(HEAD2), None).await.unwrap();
        assert_eq!(f.followups().await[0].status, TaskStatus::Done);
    }
);

store_matrix!(stale_fields_neither_open_nor_close, |store| async move {
    let f = fx(store).await;
    f.project(&snap(HEAD)).await;
    f.push(HEAD, false).await;
    f.turn(TurnState::Busy).await;
    f.advance(Duration::minutes(10)).await;
    // A webhook patch with stale checks opens nothing.
    let mut s = failing(HEAD);
    s.stale
        .insert(axle::delivery::engine::model::SnapField::Checks);
    f.project(&s).await;
    assert!(f.followups().await.is_empty());
    f.project(&failing(HEAD)).await;
    assert_eq!(f.followups().await.len(), 1);
    // Nor does an old passing result close it.
    let mut s = passing(HEAD);
    s.stale
        .insert(axle::delivery::engine::model::SnapField::Checks);
    f.project(&s).await;
    assert_eq!(f.followups().await[0].status, TaskStatus::Open);
    f.project(&passing(HEAD)).await;
    assert_eq!(f.followups().await[0].status, TaskStatus::Done);
});

store_matrix!(
    a_newer_parent_rewrite_moves_the_restack_round,
    |store| async move {
        let f = fx(store).await;
        f.project(&snap(HEAD)).await;
        f.push(HEAD, false).await;
        f.turn(TurnState::Busy).await;
        f.advance(Duration::minutes(10)).await;
        let task = f.store.get_task(f.task).await.unwrap().unwrap();
        let pr = f.store.task_pr(f.task).await.unwrap().unwrap();
        let key = snap(HEAD).key();
        let newer = "dddddddddddddddddddddddddddddddddddddddd";
        for (facts, tip) in [("first rewrite", PARENT_TIP), ("second rewrite", newer)] {
            f.delivery
                .share_restack(&f.tasks, &task, &pr, &key, facts, tip)
                .await
                .unwrap();
        }
        assert_eq!(f.followups().await.len(), 1, "one round");
        // Rebased onto the first tip only: not settled.
        f.project(&restacked(HEAD2)).await;
        assert_eq!(f.followups().await[0].status, TaskStatus::Open);
    }
);

/// The parent's pusher notes (held, free), oldest first.
async fn pusher_notes(f: &Fx) -> Vec<(String, String)> {
    use axle::service::delivery::followup::{FREE_SUBJECT, HELD_SUBJECT};
    f.store
        .task_thread(f.task)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|m| {
            let s = m.subject?;
            (s == HELD_SUBJECT || s == FREE_SUBJECT).then_some((s, m.body))
        })
        .collect()
}

store_matrix!(one_pusher_the_owner_is_told, |store| async move {
    use axle::service::delivery::followup::{FREE_SUBJECT, HELD_SUBJECT, owner_lines};
    let f = fx(store).await;
    f.project(&snap(HEAD)).await;
    f.push(HEAD, false).await;
    f.turn(TurnState::Busy).await;
    f.advance(Duration::minutes(10)).await;
    f.project(&failing(HEAD)).await;
    let sub = f.followups().await.remove(0);
    let fixer = IdentityService::resolve(
        &*f.store,
        &*f.clock,
        IdentityInput {
            project_key: Some("github.com/acme/web".into()),
            host: "mac".into(),
            harness: "codex".into(),
            session: SessionId::new(),
            token: common::token(&*f.store).await,
            folder: None,
        },
    )
    .await
    .unwrap();
    let parent = || async { f.store.get_task(f.task).await.unwrap().unwrap() };
    let held = format!(
        "PR #9's branch `feat/x` is being fixed by github.com/acme/web/mac/codex (follow-up {}). \
         Don't push to it until that's done.",
        axle::domain::short_id(sub.id)
    );

    // Claimed by another agent: one thread note, and the line in every note about the task.
    let got = f.tasks.claim(&fixer, sub.id).await.unwrap();
    assert!(
        matches!(got, axle::service::tasks::ClaimOutcome::Claimed(_)),
        "{got:?}"
    );
    assert_eq!(
        owner_lines(&*f.store, &parent().await, f.clock.now()).await,
        format!("\n{held}")
    );
    assert_eq!(
        pusher_notes(&f).await,
        [(HELD_SUBJECT.to_string(), held.clone())]
    );
    assert_eq!(
        owner_lines(&*f.store, &parent().await, f.clock.now()).await,
        format!("\n{held}")
    );
    f.tasks.renew(&fixer, sub.id).await.unwrap();
    assert_eq!(pusher_notes(&f).await.len(), 1, "told once");
    let pr = f.store.task_prs(&[f.task]).await.unwrap().remove(0);
    f.delivery
        .engine_ci_note(&parent().await, &pr, &["test".into()], None)
        .await
        .unwrap();
    let thread = f.store.task_thread(f.task).await.unwrap();
    let ci = thread
        .iter()
        .rfind(|m| m.subject.as_deref() != Some(HELD_SUBJECT))
        .unwrap();
    assert!(ci.body.ends_with(&held), "{}", ci.body);

    // Released: the owner may push again, and later notes no longer name the fixer.
    f.tasks.release(&fixer, sub.id, None).await.unwrap();
    let notes = pusher_notes(&f).await;
    assert_eq!(notes.len(), 2);
    assert_eq!(notes[1].0, FREE_SUBJECT);
    assert!(notes[1].1.contains("you can push again"), "{}", notes[1].1);
    assert_eq!(
        owner_lines(&*f.store, &parent().await, f.clock.now()).await,
        ""
    );

    // The owner's own session taking it is no second pusher: nothing is posted.
    f.tasks.claim(&f.owner, sub.id).await.unwrap();
    f.tasks.release(&f.owner, sub.id, None).await.unwrap();
    assert_eq!(pusher_notes(&f).await.len(), 2);

    // Claimed again and completed: told on the claim and again when it is done.
    f.tasks.claim(&fixer, sub.id).await.unwrap();
    f.tasks
        .complete(
            &fixer,
            sub.id,
            axle::service::tasks::Completion {
                summary: "fixed".into(),
                changed_files: vec![],
                tests: vec![],
                links: vec![],
            },
        )
        .await
        .unwrap();
    let notes = pusher_notes(&f).await;
    let subjects: Vec<&str> = notes.iter().map(|n| n.0.as_str()).collect();
    assert_eq!(
        subjects,
        [HELD_SUBJECT, FREE_SUBJECT, HELD_SUBJECT, FREE_SUBJECT]
    );
    assert!(
        notes[3].1.contains("is done: you can push again"),
        "{}",
        notes[3].1
    );
});

store_matrix!(a_second_holder_keeps_the_branch_held, |store| async move {
    use axle::service::delivery::followup::FREE_SUBJECT;
    let f = fx(store).await;
    f.project(&snap(HEAD)).await;
    f.push(HEAD, false).await;
    f.turn(TurnState::Busy).await;
    f.advance(Duration::minutes(10)).await;
    let mut s = failing(HEAD);
    s.threads.items = vec![thread(1)];
    f.project(&s).await;
    let subs = f.followups().await;
    assert_eq!(subs.len(), 2);
    let mut fixers = Vec::new();
    for harness in ["codex", "opencode"] {
        fixers.push(
            IdentityService::resolve(
                &*f.store,
                &*f.clock,
                IdentityInput {
                    project_key: Some("github.com/acme/web".into()),
                    host: "mac".into(),
                    harness: harness.into(),
                    session: SessionId::new(),
                    token: common::token(&*f.store).await,
                    folder: None,
                },
            )
            .await
            .unwrap(),
        );
    }
    f.tasks.claim(&fixers[0], subs[0].id).await.unwrap();
    f.tasks.claim(&fixers[1], subs[1].id).await.unwrap();
    f.tasks.release(&fixers[0], subs[0].id, None).await.unwrap();
    let notes = pusher_notes(&f).await;
    let free = &notes.last().unwrap();
    assert_eq!(free.0, FREE_SUBJECT);
    assert!(!free.1.contains("you can push again"), "{}", free.1);
    assert!(
        free.1
            .contains("is being fixed by github.com/acme/web/mac/opencode"),
        "{}",
        free.1
    );
    // The last holder done: now the owner may push again.
    f.tasks.release(&fixers[1], subs[1].id, None).await.unwrap();
    let notes = pusher_notes(&f).await;
    let free = notes.last().unwrap();
    assert_eq!(free.0, FREE_SUBJECT);
    let id = axle::domain::short_id(subs[1].id);
    assert!(
        free.1.starts_with(&format!("Follow-up {id} ")),
        "{}",
        free.1
    );
    assert!(free.1.contains("you can push again"), "{}", free.1);
});

store_matrix!(an_expired_holder_frees_the_branch, |store| async move {
    use axle::service::delivery::followup::{FREE_SUBJECT, HELD_SUBJECT};
    let f = fx(store).await;
    f.project(&snap(HEAD)).await;
    f.push(HEAD, false).await;
    f.turn(TurnState::Busy).await;
    f.advance(Duration::minutes(10)).await;
    f.project(&failing(HEAD)).await;
    let sub = f.followups().await.remove(0);
    let fixer = IdentityService::resolve(
        &*f.store,
        &*f.clock,
        IdentityInput {
            project_key: Some("github.com/acme/web".into()),
            host: "mac".into(),
            harness: "codex".into(),
            session: SessionId::new(),
            token: common::token(&*f.store).await,
            folder: None,
        },
    )
    .await
    .unwrap();
    f.tasks.claim(&fixer, sub.id).await.unwrap();
    assert_eq!(pusher_notes(&f).await.last().unwrap().0, HELD_SUBJECT);
    // The holder vanishes; its lease runs out with no transition. The next observation of
    // the PR tells the owner.
    f.advance(Duration::hours(2)).await;
    f.project(&failing(HEAD)).await;
    let notes = pusher_notes(&f).await;
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert_eq!(notes[1].0, FREE_SUBJECT);
    assert!(notes[1].1.contains("you can push again"), "{}", notes[1].1);
});

store_matrix!(
    a_holder_renewing_during_the_check_keeps_the_branch,
    |store| async move {
        use axle::service::delivery::followup::HELD_SUBJECT;
        let paused = common::pausing_store::PausingStore::new(store);
        let f = fx(paused.clone()).await;
        f.project(&snap(HEAD)).await;
        f.push(HEAD, false).await;
        f.turn(TurnState::Busy).await;
        f.advance(Duration::minutes(10)).await;
        f.project(&failing(HEAD)).await;
        let sub = f.followups().await.remove(0);
        let fixer = IdentityService::resolve(
            &*f.store,
            &*f.clock,
            IdentityInput {
                project_key: Some("github.com/acme/web".into()),
                host: "mac".into(),
                harness: "codex".into(),
                session: SessionId::new(),
                token: common::token(&*f.store).await,
                folder: None,
            },
        )
        .await
        .unwrap();
        f.tasks.claim(&fixer, sub.id).await.unwrap();
        f.advance(Duration::hours(2)).await;
        // The observation reads the lapsed follow-up; the holder renews before its note goes
        // out (the thread read is the note's last read).
        let mut hold = paused.pause_at("task_thread");
        let renew = async {
            hold.reached().await;
            f.store
                .touch_heartbeat(fixer.session.id, f.clock.now())
                .await
                .unwrap();
            f.tasks.renew(&fixer, sub.id).await.unwrap();
            hold.resume();
        };
        let lapsed = failing(HEAD);
        tokio::join!(f.project(&lapsed), renew);
        let notes = pusher_notes(&f).await;
        let subjects: Vec<&str> = notes.iter().map(|n| n.0.as_str()).collect();
        assert_eq!(subjects, [HELD_SUBJECT], "{notes:?}");
    }
);

/// Puts mark `head` of `rule` on PR #9 with `detail`.
async fn put_mark(f: &Fx, head: &str, rule: &str, detail: serde_json::Value) {
    f.store
        .put_engine_mark(&axle::store::EngineMarkWrite {
            key: &snap(HEAD).key(),
            head_sha: head,
            rule,
            detail: &detail,
            now: f.clock.now(),
        })
        .await
        .unwrap();
}

store_matrix!(
    ended_followup_prs_lists_open_rounds_on_ended_prs,
    |store| async move {
        let f = fx(store).await;
        f.project(&snap(HEAD)).await;
        let key = snap(HEAD).key();
        // Not rounds, or closed ones: never listed.
        put_mark(
            &f,
            "round:1",
            "pr_followup:ci",
            serde_json::json!({"closed": true}),
        )
        .await;
        put_mark(
            &f,
            "round:2:create:1",
            "pr_followup:ci",
            serde_json::json!({}),
        )
        .await;
        put_mark(&f, "round:1", "ci_note", serde_json::json!({})).await;
        put_mark(&f, HEAD, "pr_followupXci", serde_json::json!({})).await;
        let mut merged = snap(HEAD);
        merged.change.state = CrState::Merged;
        f.project(&merged).await;
        assert!(f.store.ended_followup_prs().await.unwrap().is_empty());
        // An open round on the merged PR is; one row per PR however many rounds.
        put_mark(&f, "round:2", "pr_followup:ci", serde_json::json!({})).await;
        put_mark(
            &f,
            "round:1",
            "pr_followup:review",
            serde_json::json!({"closed": false}),
        )
        .await;
        assert_eq!(
            f.store.ended_followup_prs().await.unwrap(),
            vec![(f.task, key.clone())]
        );
        // Closed, it is not.
        for (head, rule) in [
            ("round:2", "pr_followup:ci"),
            ("round:1", "pr_followup:review"),
        ] {
            f.store
                .merge_engine_mark(&axle::store::EngineMarkWrite {
                    key: &key,
                    head_sha: head,
                    rule,
                    detail: &serde_json::json!({"closed": true}),
                    now: f.clock.now(),
                })
                .await
                .unwrap();
        }
        assert!(f.store.ended_followup_prs().await.unwrap().is_empty());
    }
);

/// A creator that died after creating round 1's restack subtask and before recording it,
/// then PR #9 ends (`state`) while its creation claim is still fresh: the terminal projection
/// leaves the round open. No snapshot is stored (as when it was pruned). The leader's sweep
/// adopts the subtask once the claim is stale and closes it; a second sweep finds nothing.
async fn sweep_settles_an_ended_pr(store: Arc<dyn Store>, state: CrState) -> TaskStatus {
    let f = fx(store).await;
    f.project(&snap(HEAD)).await;
    f.push(HEAD, false).await;
    f.turn(TurnState::Busy).await;
    let task = f.store.get_task(f.task).await.unwrap().unwrap();
    let pr = f.store.task_pr(f.task).await.unwrap().unwrap();
    // A pending restack round (the owner is within the grace).
    f.delivery
        .share_restack(
            &f.tasks,
            &task,
            &pr,
            &snap(HEAD).key(),
            "Parent PR #8 moved.",
            PARENT_TIP,
        )
        .await
        .unwrap();
    put_mark(
        &f,
        "round:1:create:1",
        "pr_followup:restack",
        serde_json::json!({}),
    )
    .await;
    let orphan = f
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: task.project_id,
                parent_id: Some(task.id),
                title: "Restack PR #9".into(),
                body:
                    "b\n\nAxle follow-up round: github.com/acme/web#9 pr_followup:restack round:1"
                        .into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    let mut ended = snap(HEAD);
    ended.change.state = state;
    f.project(&ended).await;
    let status = || async { f.store.get_task(orphan.id).await.unwrap().unwrap().status };
    assert_eq!(status().await, TaskStatus::Open, "the claim is fresh");
    assert_eq!(f.delivery.sweep_ended_followups(&f.tasks).await.unwrap(), 1);
    assert_eq!(
        status().await,
        TaskStatus::Open,
        "still fresh: the sweep waits"
    );

    f.advance(Duration::minutes(6)).await;
    assert_eq!(f.delivery.sweep_ended_followups(&f.tasks).await.unwrap(), 1);
    assert!(f.store.ended_followup_prs().await.unwrap().is_empty());
    assert_eq!(f.delivery.sweep_ended_followups(&f.tasks).await.unwrap(), 0);
    status().await
}

store_matrix!(
    sweep_closes_a_lost_followup_on_a_merged_pr,
    |store| async move {
        assert_eq!(
            sweep_settles_an_ended_pr(store, CrState::Merged).await,
            TaskStatus::Done
        );
    }
);

store_matrix!(
    sweep_cancels_a_lost_followup_on_a_closed_pr,
    |store| async move {
        assert_eq!(
            sweep_settles_an_ended_pr(store, CrState::Closed).await,
            TaskStatus::Cancelled
        );
    }
);

/// PR #9 at `head`, removed from the merge queue (removal `id`, for `reason`) at that head.
fn dequeued(head: &str, id: &str, reason: &str) -> PrSnapshot {
    let mut s = snap(head);
    s.checks.rollup = CheckRollup::Passing;
    s.merge_queue = Some(
        serde_json::from_value(serde_json::json!({
            "entry": null,
            "removed": {
                "id": id, "at": "2026-12-09T09:00:00Z", "reason": reason, "head_sha": head,
                "group_sha": "9999999999999999999999999999999999999999",
                "failed_jobs": ["integration (ubuntu)"],
                "run_url": "https://github.com/acme/web/actions/runs/77"
            }
        }))
        .unwrap(),
    );
    s
}

/// PR #9 back in the merge queue, its merge group in `state`.
fn requeued(head: &str, state: &str) -> PrSnapshot {
    let mut s = passing(head);
    s.merge_queue = Some(
        serde_json::from_value(serde_json::json!({
            "entry": {"state": state, "position": 1, "enqueued_at": "2026-12-09T09:30:00Z"}
        }))
        .unwrap(),
    );
    s
}

impl Fx {
    /// The dequeue note for removal `id` went out, as the rule pass sends it.
    async fn dequeue_noted(&self, head: &str, id: &str) {
        let key = snap(head).key();
        let idem = format!("dequeue_note:github.com/acme/web#9@{id}:task:{}", self.task);
        self.store
            .record_engine_action(&axle::store::EngineActionWrite {
                key: &key,
                head_sha: head,
                rule: "dequeue_note",
                task_id: Some(self.task.as_uuid()),
                decision: axle::store::DecisionKind::Action,
                action_kind: Some("note_dequeued"),
                idempotency_key: Some(&idem),
                reason: "dequeued",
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
    }

    /// A busy owner who pushed `HEAD` in full, past the grace, with removal `rm1` noted.
    async fn away_and_dequeued(&self, reason: &str) {
        self.project(&snap(HEAD)).await;
        self.push(HEAD, false).await;
        self.turn(TurnState::Busy).await;
        self.advance(Duration::minutes(10)).await;
        self.dequeue_noted(HEAD, "rm1").await;
        self.project(&dequeued(HEAD, "rm1", reason)).await;
    }
}

store_matrix!(failed_merge_group_opens_one_followup, |store| async move {
    let f = fx(store).await;
    f.project(&snap(HEAD)).await;
    f.push(HEAD, false).await;
    f.turn(TurnState::Busy).await;
    f.advance(Duration::minutes(10)).await;
    // Not before its dequeue note went out.
    f.project(&dequeued(HEAD, "rm1", "FAILED_CHECKS")).await;
    assert!(f.followups().await.is_empty(), "waits for the dequeue note");

    f.dequeue_noted(HEAD, "rm1").await;
    f.project(&dequeued(HEAD, "rm1", "FAILED_CHECKS")).await;
    let subs = f.followups().await;
    assert_eq!(subs.len(), 1);
    let sub = &subs[0];
    assert_eq!(sub.title, "Fix merge-queue CI on PR #9");
    assert_eq!(sub.status, TaskStatus::Open);
    assert!(sub.body.contains("integration (ubuntu)"), "{}", sub.body);
    assert!(
        sub.body
            .contains("https://github.com/acme/web/actions/runs/77")
    );
    assert!(sub.body.contains("git push origin HEAD:feat/x"));
    assert!(sub.body.contains("pr_followup:merge_queue"));
    let t = f.store.get_task(f.task).await.unwrap().unwrap();
    assert_eq!(t.owner_session_id, Some(f.owner.session.id));

    // Another pass of the same removal opens no second one.
    f.project(&dequeued(HEAD, "rm1", "FAILED_CHECKS")).await;
    assert_eq!(f.followups().await.len(), 1);
});

store_matrix!(
    merge_queue_followup_waits_for_the_grace,
    |store| async move {
        let f = fx(store).await;
        f.project(&snap(HEAD)).await;
        f.push(HEAD, false).await;
        f.turn(TurnState::Busy).await;
        f.advance(Duration::minutes(2)).await;
        f.dequeue_noted(HEAD, "rm1").await;
        f.project(&dequeued(HEAD, "rm1", "FAILED_CHECKS")).await;
        assert!(f.followups().await.is_empty(), "still within the grace");
        f.advance(Duration::minutes(4)).await;
        f.project(&dequeued(HEAD, "rm1", "FAILED_CHECKS")).await;
        assert_eq!(f.followups().await.len(), 1);
    }
);

store_matrix!(
    merge_queue_followup_closes_on_a_passing_merge_group,
    |store| async move {
        let f = fx(store).await;
        f.away_and_dequeued("FAILED_CHECKS").await;
        assert_eq!(f.followups().await.len(), 1);
        // Back in the queue, its merge group still running: not clean yet.
        f.project(&requeued(HEAD, "awaiting_checks")).await;
        assert_eq!(f.followups().await[0].status, TaskStatus::Open);
        f.project(&requeued(HEAD, "mergeable")).await;
        assert_eq!(f.followups().await[0].status, TaskStatus::Done);
    }
);

store_matrix!(
    merge_queue_followup_closes_on_a_green_push,
    |store| async move {
        let f = fx(store).await;
        f.away_and_dequeued("FAILED_CHECKS").await;
        assert_eq!(f.followups().await.len(), 1);
        // A push drops the removal; the PR's own CI is not green yet at the new head.
        f.project(&snap(HEAD2)).await;
        assert_eq!(f.followups().await[0].status, TaskStatus::Open);
        f.project(&passing(HEAD2)).await;
        assert_eq!(f.followups().await[0].status, TaskStatus::Done);
    }
);

store_matrix!(
    merge_conflict_removal_opens_no_merge_queue_followup,
    |store| async move {
        let f = fx(store).await;
        f.away_and_dequeued("MERGE_CONFLICT").await;
        assert!(f.followups().await.is_empty());
    }
);

store_matrix!(
    a_merge_queue_round_carries_its_removal_from_its_insert,
    |store| async move {
        use axle::service::delivery::followup::{FollowupKind, MARK_FACTS, MARK_REMOVAL};
        let f = fx(store).await;
        f.project(&snap(HEAD)).await;
        f.push(HEAD, false).await;
        let key = snap(HEAD).key();
        let pr = f.store.task_pr(f.task).await.unwrap().unwrap();
        // The round alone, as if its creator stopped straight after claiming it.
        let mark = f
            .delivery
            .claim_round(
                &key,
                &[],
                FollowupKind::MergeQueue,
                &pr,
                serde_json::json!({
                    MARK_REMOVAL: "rm1",
                    MARK_FACTS: "Failing jobs: integration (ubuntu). Merge-group run: \
                                 https://github.com/acme/web/actions/runs/77.",
                }),
            )
            .await
            .unwrap()
            .unwrap();
        let stored = f
            .store
            .engine_marks(&key)
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.head_sha == mark.head_sha && m.rule == mark.rule)
            .unwrap();
        assert_eq!(stored.detail[MARK_REMOVAL], "rm1");

        // The next pass recognises removal rm1: it finishes that round, opens no second one.
        f.turn(TurnState::Busy).await;
        f.advance(Duration::minutes(10)).await;
        f.dequeue_noted(HEAD, "rm1").await;
        f.project(&dequeued(HEAD, "rm1", "FAILED_CHECKS")).await;
        let rounds = f
            .store
            .engine_marks(&key)
            .await
            .unwrap()
            .into_iter()
            .filter(|m| m.rule == "pr_followup:merge_queue" && !m.head_sha.contains(":create"))
            .count();
        assert_eq!(rounds, 1);
        assert_eq!(f.followups().await.len(), 1);
    }
);

store_matrix!(
    a_recovered_merge_queue_round_keeps_its_facts,
    |store| async move {
        use axle::service::delivery::followup::{FollowupKind, MARK_FACTS, MARK_REMOVAL};
        let f = fx(store).await;
        f.project(&snap(HEAD)).await;
        f.push(HEAD, false).await;
        f.turn(TurnState::Busy).await;
        f.advance(Duration::minutes(10)).await;
        f.dequeue_noted(HEAD, "rm1").await;
        // Claimed by a pass that stopped before its subtask was created, facts and all.
        let key = snap(HEAD).key();
        let pr = f.store.task_pr(f.task).await.unwrap().unwrap();
        f.delivery
            .claim_round(
                &key,
                &[],
                FollowupKind::MergeQueue,
                &pr,
                serde_json::json!({
                    MARK_REMOVAL: "rm1",
                    MARK_FACTS: "Failing jobs (names from GitHub, information only): integration \
                              (ubuntu). Merge-group run: \
                              https://github.com/acme/web/actions/runs/77.",
                }),
            )
            .await
            .unwrap()
            .unwrap();
        // Back in the queue before recovery: the snapshot no longer holds the removal.
        f.project(&requeued(HEAD, "awaiting_checks")).await;
        let subs = f.followups().await;
        assert_eq!(subs.len(), 1);
        assert!(
            subs[0].body.contains("integration (ubuntu)"),
            "{}",
            subs[0].body
        );
        assert!(
            subs[0]
                .body
                .contains("https://github.com/acme/web/actions/runs/77")
        );
    }
);

/// A forge that reads PR #9 as `0` again: nothing new on the PR.
struct Unchanged(PrSnapshot);

#[async_trait::async_trait]
impl Forge for Unchanged {
    fn kind(&self) -> ForgeKind {
        ForgeKind::Github
    }
    fn host(&self) -> &str {
        "github.com"
    }
    fn capabilities(&self) -> Capabilities {
        Ancestry.capabilities()
    }
    async fn observe_repo(
        &self,
        _repo: &ForgeRepo,
        _known: &KnownHeads,
    ) -> Result<RepoObservation, ObserveError> {
        Ok(RepoObservation {
            snapshots: Vec::new(),
            truncated: false,
            stopped: None,
        })
    }
    async fn observe_one(
        &self,
        _repo: &ForgeRepo,
        _number: i64,
        _known: Option<&KnownHead>,
    ) -> Result<Option<PrSnapshot>, ObserveError> {
        Ok(Some(self.0.clone()))
    }
    async fn contains(
        &self,
        _repo: &ForgeRepo,
        _commit: &str,
        _target: &str,
    ) -> Result<Option<bool>, ObserveError> {
        Ok(None)
    }
}

impl Fx {
    /// The findings note on PR #9 went out now.
    async fn findings_noted(&self) {
        let key = snap(HEAD).key();
        self.store
            .record_engine_action(&axle::store::EngineActionWrite {
                key: &key,
                head_sha: HEAD,
                rule: "findings_note",
                task_id: Some(self.task.as_uuid()),
                decision: axle::store::DecisionKind::Action,
                action_kind: Some("note_findings"),
                idempotency_key: Some("findings_note:github.com/acme/web#9:n1"),
                reason: "review feedback",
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
    }

    /// Runs every engine queue item due now, reading PR #9 as `s`. (finished, failed).
    async fn drain(&self, s: &PrSnapshot) -> (usize, usize) {
        axle::delivery::engine::observe::Observer::new(
            self.store.clone(),
            self.clock.clone(),
            Arc::new(Unchanged(s.clone())),
            Arc::new(|_| {}),
        )
        .with_projector(Arc::new(self.projector()))
        .drain(1, Duration::minutes(10))
        .await
    }
}

/// PR #9 with an open review thread.
fn reviewed() -> PrSnapshot {
    let mut s = snap(HEAD);
    s.threads.items = vec![thread(1)];
    s
}

store_matrix!(
    a_review_followup_opens_when_the_grace_ends,
    |store| async move {
        let f = fx(store).await;
        f.project(&snap(HEAD)).await;
        f.push(HEAD, false).await;
        f.turn(TurnState::Busy).await;
        f.advance(Duration::minutes(1)).await;
        f.findings_noted().await;
        f.advance(Duration::minutes(1)).await;
        f.project(&reviewed()).await;
        assert!(f.followups().await.is_empty(), "within the grace");
        // The owner keeps taking new turns: each one used to restart the grace.
        f.advance(Duration::minutes(2)).await;
        f.turn(TurnState::Idle).await;
        f.turn(TurnState::Busy).await;
        // Nothing new on the PR: only the re-check queued at the grace's end reads it.
        f.advance(Duration::minutes(2)).await;
        assert_eq!(f.drain(&reviewed()).await, (0, 0), "not due yet");
        f.advance(Duration::minutes(1)).await;
        assert_eq!(f.drain(&reviewed()).await, (1, 0));
        let subs = f.followups().await;
        assert_eq!(subs.len(), 1);
        assert_eq!(subs[0].title, "Fix review on PR #9");
        // Opened once: no further re-check, and another read opens no second one.
        assert_eq!(f.drain(&reviewed()).await, (0, 0));
        f.project(&reviewed()).await;
        assert_eq!(f.followups().await.len(), 1);
    }
);

store_matrix!(
    an_owner_who_pushed_within_the_grace_gets_no_review_followup,
    |store| async move {
        let f = fx(store).await;
        f.project(&snap(HEAD)).await;
        f.push(HEAD, false).await;
        f.turn(TurnState::Busy).await;
        f.advance(Duration::minutes(1)).await;
        f.findings_noted().await;
        f.advance(Duration::minutes(1)).await;
        f.project(&reviewed()).await;
        // The owner pushes a fix attempt in a new turn.
        f.advance(Duration::minutes(2)).await;
        f.turn(TurnState::Idle).await;
        f.turn(TurnState::Busy).await;
        f.push(HEAD, false).await;
        f.advance(Duration::minutes(3)).await;
        assert_eq!(f.drain(&reviewed()).await, (1, 0));
        assert!(f.followups().await.is_empty(), "the owner is at it");
        // Read while held, under its lease: the next re-check waits for the grace again.
        assert_eq!(f.drain(&reviewed()).await, (0, 0));
        f.advance(Duration::minutes(5)).await;
        assert_eq!(f.drain(&reviewed()).await, (1, 0));
    }
);

store_matrix!(
    external_user_push_pauses_followup_until_owner_resumes,
    |store| async move {
        let f = fx(store).await;
        f.project(&snap(HEAD)).await;
        f.push(HEAD, false).await;
        f.turn(TurnState::Busy).await;
        f.advance(Duration::minutes(10)).await;
        f.stored(&snap(HEAD)).await;
        let repo = ForgeRepo {
            forge: ForgeKind::Github,
            host: "github.com".into(),
            path: "acme/web".into(),
        };
        let fact = axle::delivery::engine::webhook::PushFact {
            branch: "feat/x".into(),
            after: HEAD2.into(),
            sender_login: Some("octocat".into()),
            sender_kind: Some("User".into()),
        };
        assert_eq!(
            axle::service::delivery::followup::pause_after_external_user_push(
                &*f.store,
                &repo,
                &fact,
                f.clock.now(),
                f.clock.now(),
            )
            .await
            .unwrap(),
            1
        );

        f.project(&failing(HEAD2)).await;
        assert!(f.followups().await.is_empty());
        let paused = f.store.get_task(f.task).await.unwrap().unwrap();
        assert_eq!(paused.status, TaskStatus::Blocked);
        assert_eq!(
            paused.block.unwrap().waiting_on,
            Some(axle::domain::WaitingOn::Human)
        );
        let thread = f.store.task_thread(f.task).await.unwrap();
        assert!(
            thread
                .iter()
                .any(|m| m.body.contains("external user push by octocat"))
        );

        let resumed = f.tasks.claim(&f.owner, f.task).await.unwrap();
        assert!(matches!(
            resumed,
            axle::service::tasks::ClaimOutcome::Claimed(_)
        ));
        // The owner takes the pushed head and is away again, so the fix may be handed off.
        f.push(HEAD2, false).await;
        f.turn(TurnState::Busy).await;
        f.advance(Duration::minutes(10)).await;
        f.project(&failing(HEAD2)).await;
        assert_eq!(
            f.followups().await.len(),
            1,
            "owner resume clears the pause"
        );
    }
);

impl Fx {
    /// A verified GitHub user push of `head` on `feat/x`, received at `received_at` and worked
    /// now: how many PRs it paused.
    async fn user_push(&self, head: &str, received_at: OffsetDateTime) -> usize {
        let repo = ForgeRepo {
            forge: ForgeKind::Github,
            host: "github.com".into(),
            path: "acme/web".into(),
        };
        let fact = axle::delivery::engine::webhook::PushFact {
            branch: "feat/x".into(),
            after: head.into(),
            sender_login: Some("mariomeyer".into()),
            sender_kind: Some("User".into()),
        };
        axle::service::delivery::followup::pause_after_external_user_push(
            &*self.store,
            &repo,
            &fact,
            received_at,
            self.clock.now(),
        )
        .await
        .unwrap()
    }

    /// Stores a pre-push intent mark as `POST /v1/push-intent` writes it.
    async fn intent(&self, task: TaskId, session: SessionId, epoch: i64, head: &str, at: i64) {
        let detail = serde_json::json!({
            "task_id": task, "session_id": session, "lease_epoch": epoch,
            "branch": "feat/x", "head": head, "at": at,
            "expires_at": at + axle::service::delivery::followup::PUSH_INTENT_TTL.whole_seconds(),
        });
        let mark_head = format!("intent:{task}:{session}:{epoch}:{head}");
        assert!(
            self.store
                .put_engine_mark(&axle::store::EngineMarkWrite {
                    key: &snap(HEAD).key(),
                    head_sha: &mark_head,
                    rule: axle::service::delivery::followup::PUSH_INTENT_RULE,
                    detail: &detail,
                    now: self.clock.now(),
                })
                .await
                .unwrap()
        );
    }

    async fn taken_over(&self) -> bool {
        self.store
            .engine_marks(&snap(HEAD).key())
            .await
            .unwrap()
            .iter()
            .any(|m| m.rule == "pr_followup:external_user_push")
    }

    async fn epoch(&self) -> i64 {
        self.store
            .get_task(self.task)
            .await
            .unwrap()
            .unwrap()
            .lease_epoch
    }
}

store_matrix!(
    holders_recorded_push_is_not_an_external_push,
    |store| async move {
        let f = fx(store).await;
        f.project(&snap(HEAD)).await;
        f.stored(&snap(HEAD)).await;
        let before = f.store.get_task(f.task).await.unwrap().unwrap();
        // The post-push report lands before the webhook is worked.
        f.push(HEAD2, false).await;
        assert_eq!(f.user_push(HEAD2, f.clock.now()).await, 0);
        assert!(!f.taken_over().await);
        let after = f.store.get_task(f.task).await.unwrap().unwrap();
        assert_eq!(after.status, TaskStatus::Claimed);
        assert_eq!(after.owner_session_id, Some(f.owner.session.id));
        assert_eq!(after.lease_epoch, before.lease_epoch);
        assert!(
            !f.store
                .task_thread(f.task)
                .await
                .unwrap()
                .iter()
                .any(|m| m.body.contains("external user push"))
        );
    }
);

store_matrix!(
    holders_push_from_a_dirty_worktree_is_not_an_external_push,
    |store| async move {
        let f = fx(store).await;
        f.project(&snap(HEAD)).await;
        f.stored(&snap(HEAD)).await;
        // The push went through; uncommitted files only mark the receipt `unpushed`.
        f.push(HEAD2, true).await;
        assert_eq!(f.user_push(HEAD2, f.clock.now()).await, 0);
        assert!(!f.taken_over().await);
    }
);

store_matrix!(
    a_receipt_for_another_head_or_without_a_live_lease_still_pauses,
    |store| async move {
        let f = fx(store).await;
        f.project(&snap(HEAD)).await;
        f.stored(&snap(HEAD)).await;
        // Same login, same branch, but the holder pushed a different head.
        f.push(HEAD, false).await;
        assert_eq!(f.user_push(HEAD2, f.clock.now()).await, 1);
    }
);

store_matrix!(
    a_receipt_after_the_lease_ran_out_still_pauses,
    |store| async move {
        let f = fx(store).await;
        f.project(&snap(HEAD)).await;
        f.stored(&snap(HEAD)).await;
        f.push(HEAD2, false).await;
        f.advance(Duration::hours(3)).await;
        assert_eq!(f.user_push(HEAD2, f.clock.now()).await, 1);
    }
);

store_matrix!(
    holders_push_intent_covers_a_webhook_before_the_push_report,
    |store| async move {
        let f = fx(store).await;
        f.project(&snap(HEAD)).await;
        f.stored(&snap(HEAD)).await;
        let at = f.clock.now().unix_timestamp();
        f.intent(f.task, f.owner.session.id, f.epoch().await, HEAD2, at)
            .await;
        // Received 5 s after the intent, worked a minute later from the delivery queue.
        let received = f.clock.now() + Duration::seconds(5);
        f.clock.advance(Duration::minutes(1));
        assert_eq!(f.user_push(HEAD2, received).await, 0);
        assert!(!f.taken_over().await);
        let task = f.store.get_task(f.task).await.unwrap().unwrap();
        assert_eq!(task.status, TaskStatus::Claimed);
        assert_eq!(task.owner_session_id, Some(f.owner.session.id));
    }
);

store_matrix!(
    stale_or_mismatched_push_intents_do_not_prevent_the_pause,
    |store| async move {
        let f = fx(store).await;
        f.project(&snap(HEAD)).await;
        f.stored(&snap(HEAD)).await;
        let now = f.clock.now();
        let at = now.unix_timestamp();
        let epoch = f.epoch().await;
        // A previous lease, another session, another head, an intent written after the
        // webhook arrived, and one that expired before it did.
        f.intent(f.task, f.owner.session.id, epoch - 1, HEAD2, at)
            .await;
        f.intent(f.task, SessionId::new(), epoch, HEAD2, at).await;
        f.intent(f.task, f.owner.session.id, epoch, HEAD, at).await;
        assert_eq!(f.user_push(HEAD2, now - Duration::seconds(1)).await, 1);
        assert!(f.taken_over().await);
    }
);

store_matrix!(
    an_expired_push_intent_does_not_prevent_the_pause,
    |store| async move {
        let f = fx(store).await;
        f.project(&snap(HEAD)).await;
        f.stored(&snap(HEAD)).await;
        let now = f.clock.now();
        f.intent(
            f.task,
            f.owner.session.id,
            f.epoch().await,
            HEAD2,
            now.unix_timestamp(),
        )
        .await;
        let late = now + axle::service::delivery::followup::PUSH_INTENT_TTL;
        assert_eq!(f.user_push(HEAD2, late).await, 1);
    }
);

store_matrix!(
    a_followup_holders_push_is_not_an_external_push,
    |store| async move {
        let f = fx(store).await;
        f.project(&snap(HEAD)).await;
        f.push(HEAD, false).await;
        f.turn(TurnState::Busy).await;
        f.advance(Duration::minutes(10)).await;
        f.project(&failing(HEAD)).await;
        let followup = f.followups().await.remove(0);
        let fixer = IdentityService::resolve(
            &*f.store,
            &*f.clock,
            IdentityInput {
                project_key: Some("github.com/acme/web".into()),
                host: "box".into(),
                harness: "codex".into(),
                session: SessionId::new(),
                token: common::token(&*f.store).await,
                folder: None,
            },
        )
        .await
        .unwrap();
        let claimed = f.tasks.claim(&fixer, followup.id).await.unwrap();
        assert!(
            matches!(claimed, axle::service::tasks::ClaimOutcome::Claimed(_)),
            "{claimed:?}"
        );
        let ws = axle::service::tasks::WorkspaceInput::new("/w/y", Some("feat/x")).unwrap();
        f.tasks
            .set_workspace(&fixer, followup.id, &ws)
            .await
            .unwrap();
        let pushed = f
            .tasks
            .record_push(&fixer, "/w/y", "feat/x", HEAD2, false, false, None, None)
            .await
            .unwrap();
        assert_eq!(pushed, vec![followup.id]);
        f.stored(&snap(HEAD)).await;
        assert_eq!(f.user_push(HEAD2, f.clock.now()).await, 0);
        assert!(!f.taken_over().await);
        assert_eq!(
            f.store.get_task(followup.id).await.unwrap().unwrap().status,
            TaskStatus::Claimed
        );
    }
);

store_matrix!(
    ci_and_conflict_followups_reserve_one_shared_round_slot,
    |store| async move {
        use axle::service::delivery::followup::FollowupKind;

        let f = fx(store).await;
        f.project(&failing(HEAD)).await;
        let key = snap(HEAD).key();
        let pr = f.store.task_pr(f.task).await.unwrap().unwrap();
        let marks = f.store.engine_marks(&key).await.unwrap();
        let ci = f
            .delivery
            .claim_round(&key, &marks, FollowupKind::Ci, &pr, serde_json::json!({}))
            .await
            .unwrap();
        assert!(ci.is_some());

        // A concurrent projector with the same stale snapshot tries the other kind. Its
        // unique reservation for the same slot loses, so a shared cap cannot be exceeded.
        let conflict = f
            .delivery
            .claim_round(
                &key,
                &marks,
                FollowupKind::Conflict,
                &pr,
                serde_json::json!({}),
            )
            .await
            .unwrap();
        assert!(conflict.is_none());
        let reservations = f
            .store
            .engine_marks(&key)
            .await
            .unwrap()
            .into_iter()
            .filter(|m| m.rule == "pr_followup:ci_conflict_budget")
            .count();
        assert_eq!(reservations, 1);
    }
);

store_matrix!(
    orphaned_ci_conflict_reservation_is_reclaimed_after_it_goes_stale,
    |store| async move {
        use axle::service::delivery::followup::FollowupKind;

        let f = fx(store).await;
        f.project(&failing(HEAD)).await;
        let key = snap(HEAD).key();
        let pr = f.store.task_pr(f.task).await.unwrap().unwrap();
        // A caller reserved the next slot and stopped before writing its round.
        let opened = f
            .store
            .engine_marks(&key)
            .await
            .unwrap()
            .iter()
            .filter(|m| {
                m.rule.starts_with("pr_followup:")
                    && m.rule != "pr_followup:ci_conflict_budget"
                    && m.head_sha.starts_with("round:")
                    && !m.head_sha.contains(":create")
            })
            .count();
        let orphan = format!("ci_conflict:reservation:{}:1", opened + 1);
        assert!(
            f.store
                .put_engine_mark(&axle::store::EngineMarkWrite {
                    key: &key,
                    head_sha: &orphan,
                    rule: "pr_followup:ci_conflict_budget",
                    detail: &serde_json::json!({}),
                    now: f.clock.now(),
                })
                .await
                .unwrap()
        );
        let marks = f.store.engine_marks(&key).await.unwrap();
        let fresh = f
            .delivery
            .claim_round(&key, &marks, FollowupKind::Ci, &pr, serde_json::json!({}))
            .await
            .unwrap();
        assert!(
            fresh.is_none(),
            "a fresh reservation may still be in flight"
        );

        f.advance(Duration::minutes(10)).await;
        let marks = f.store.engine_marks(&key).await.unwrap();
        let reclaimed = f
            .delivery
            .claim_round(&key, &marks, FollowupKind::Ci, &pr, serde_json::json!({}))
            .await
            .unwrap();
        assert!(reclaimed.is_some(), "a stale orphaned slot is reclaimed");
    }
);

store_matrix!(
    stalled_reservation_holder_cannot_open_a_round_over_its_reclaimed_slot,
    |store| async move {
        use axle::service::delivery::followup::FollowupKind;

        let pausing = common::pausing_store::PausingStore::new(store);
        let f = fx(pausing.clone()).await;
        f.project(&failing(HEAD)).await;
        let key = snap(HEAD).key();
        let pr = f.store.task_pr(f.task).await.unwrap().unwrap();
        let opened = |marks: &[axle::store::EngineMark]| {
            marks
                .iter()
                .filter(|m| {
                    (m.rule == FollowupKind::Ci.rule() || m.rule == FollowupKind::Conflict.rule())
                        && m.head_sha.starts_with("round:")
                        && !m.head_sha.contains(":create")
                })
                .count()
        };
        let before = opened(&f.store.engine_marks(&key).await.unwrap());

        // A reserves the next slot, then stalls before it writes its round.
        let mut held = pausing.pause_at("put_engine_mark_capped");
        let a = {
            let (delivery, key, pr) = (f.delivery.clone(), key.clone(), pr.clone());
            let marks = f.store.engine_marks(&key).await.unwrap();
            tokio::spawn(async move {
                delivery
                    .claim_round(&key, &marks, FollowupKind::Ci, &pr, serde_json::json!({}))
                    .await
                    .unwrap()
            })
        };
        held.reached().await;

        // A's reservation goes stale; B reclaims the slot and opens its round.
        f.advance(Duration::minutes(10)).await;
        let marks = f.store.engine_marks(&key).await.unwrap();
        let b = f
            .delivery
            .claim_round(
                &key,
                &marks,
                FollowupKind::Conflict,
                &pr,
                serde_json::json!({}),
            )
            .await
            .unwrap();
        assert!(b.is_some(), "the stale slot is reclaimed");

        held.resume();
        assert!(
            a.await.unwrap().is_none(),
            "the stalled holder's round is fenced"
        );
        assert_eq!(
            opened(&f.store.engine_marks(&key).await.unwrap()),
            before + 1,
            "one round per slot"
        );
    }
);

store_matrix!(
    ended_pr_settles_round_even_when_takeover_pause_is_active,
    |store| async move {
        let f = fx(store).await;
        f.project(&snap(HEAD)).await;
        f.push(HEAD, false).await;
        f.turn(TurnState::Busy).await;
        f.advance(Duration::minutes(10)).await;
        f.project(&failing(HEAD)).await;
        let followup = f.followups().await.remove(0);

        f.stored(&snap(HEAD)).await;
        let repo = ForgeRepo {
            forge: ForgeKind::Github,
            host: "github.com".into(),
            path: "acme/web".into(),
        };
        let push = axle::delivery::engine::webhook::PushFact {
            branch: "feat/x".into(),
            after: HEAD2.into(),
            sender_login: Some("octocat".into()),
            sender_kind: Some("User".into()),
        };
        axle::service::delivery::followup::pause_after_external_user_push(
            &*f.store,
            &repo,
            &push,
            f.clock.now(),
            f.clock.now(),
        )
        .await
        .unwrap();

        let mut ended = failing(HEAD2);
        ended.change.state = CrState::Closed;
        f.project(&ended).await;
        f.delivery.sweep_ended_followups(&f.tasks).await.unwrap();
        assert_eq!(
            f.store.get_task(followup.id).await.unwrap().unwrap().status,
            TaskStatus::Cancelled
        );
    }
);

store_matrix!(
    github_bot_push_does_not_pause_followups,
    |store| async move {
        let f = fx(store).await;
        f.project(&snap(HEAD)).await;
        f.stored(&snap(HEAD)).await;
        let repo = ForgeRepo {
            forge: ForgeKind::Github,
            host: "github.com".into(),
            path: "acme/web".into(),
        };
        let bot = axle::delivery::engine::webhook::PushFact {
            branch: "feat/x".into(),
            after: HEAD2.into(),
            sender_login: Some("axle[bot]".into()),
            sender_kind: Some("Bot".into()),
        };
        assert_eq!(
            axle::service::delivery::followup::pause_after_external_user_push(
                &*f.store,
                &repo,
                &bot,
                f.clock.now(),
                f.clock.now(),
            )
            .await
            .unwrap(),
            0
        );
        assert_eq!(
            f.store.get_task(f.task).await.unwrap().unwrap().status,
            TaskStatus::Claimed
        );
    }
);

/// The round-cap lock is per PR: a writer on another PR does not wait for it, two rules on
/// the same PR still share one cap.
#[cfg(feature = "pg-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn round_cap_lock_is_per_pr() {
    let (store, schema) = common::pg_store().await;
    let raw = schema.pool().await;
    let outcome = common::catch_body(round_cap_lock_body(store, raw)).await;
    schema.drop().await;
    common::resume(outcome);
}

#[cfg(feature = "pg-tests")]
async fn round_cap_lock_body(store: Arc<dyn Store>, raw: sqlx::PgPool) {
    use std::time::Duration as Wait;
    let key = |number| axle::store::PrKey {
        forge: "github".into(),
        host: "github.com".into(),
        repo_path: "acme/web".into(),
        number,
    };
    let (k1, k2) = (key(1), key(2));
    let detail = serde_json::json!({});
    let mark = |k: &'static axle::store::PrKey, head: &'static str, rule: &'static str| {
        let store = store.clone();
        let detail = detail.clone();
        async move {
            let w = axle::store::EngineMarkWrite {
                key: k,
                head_sha: head,
                rule,
                detail: &detail,
                now: T0,
            };
            store
                .put_engine_mark_capped(&w, &["a", "b"], 1)
                .await
                .unwrap()
        }
    };
    let (k1, k2): (&'static _, &'static _) = (Box::leak(Box::new(k1)), Box::leak(Box::new(k2)));

    // A raw transaction holds PR 1's lock, as put_engine_mark_capped takes it.
    let mut tx = raw.begin().await.unwrap();
    sqlx::query(
        "SELECT pg_advisory_xact_lock($1, hashtext(current_setting('axl.scope_id')
             || '/' || $2 || '/' || $3 || '/' || $4 || '/' || $5::text))",
    )
    .bind(0x6178_6c62_i32)
    .bind(&k1.forge)
    .bind(&k1.host)
    .bind(&k1.repo_path)
    .bind(k1.number)
    .execute(&mut *tx)
    .await
    .unwrap();

    let other = tokio::time::timeout(Wait::from_secs(2), mark(k2, "round:1", "a"))
        .await
        .expect("another PR does not wait");
    assert!(other);
    let mut same = tokio::spawn(mark(k1, "round:1", "a"));
    assert!(
        tokio::time::timeout(Wait::from_millis(500), &mut same)
            .await
            .is_err(),
        "the same PR waits for the lock"
    );
    tx.commit().await.unwrap();
    assert!(
        tokio::time::timeout(Wait::from_secs(30), same)
            .await
            .unwrap()
            .unwrap()
    );

    // Two rules racing for the one round of a fresh PR.
    let k3: &'static _ = Box::leak(Box::new(key(3)));
    let (x, y) = tokio::join!(mark(k3, "round:1", "a"), mark(k3, "round:1", "b"));
    assert_eq!(u8::from(x) + u8::from(y), 1, "exactly one round opens");
    raw.close().await;
}
