//! The engine's projector: what a stored snapshot writes to Axle's own rows (the PR row, CI,
//! file reservations, conflict episodes, review state, rounds and findings), the duties the
//! old poller had besides its rules.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::delivery::engine::model::{CheckRollup, CheckState, CrState, MergeState, PrSnapshot};
use axle::delivery::engine::project::Projector;
use axle::delivery::engine::review::{Codex, verdict_marker};
use axle::domain::{
    CiState, DeliveryStage, FindingState, PrState, ReviewState, SessionId, TaskEventKind, TaskId,
    TaskStatus,
};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::Store;
use time::Duration;
use time::OffsetDateTime;
use time::macros::datetime;

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);
const CODEX: &str = "chatgpt-codex-connector";

pub struct Fx {
    pub store: Arc<dyn Store>,
    pub clock: Arc<TestClock>,
    pub delivery: Arc<DeliveryService>,
    pub tasks: TaskService,
    pub owner: axle::service::identity::Resolved,
    pub project: axle::domain::Project,
    pub task: TaskId,
}

pub async fn fx(store: Arc<dyn Store>) -> Fx {
    let clock = Arc::new(TestClock::new(T0));
    let tasks = TaskService::new(
        store.clone(),
        clock.clone(),
        Duration::minutes(15),
        Duration::hours(2),
        Duration::seconds(90),
    );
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
    let t = new_task(&tasks, &owner, &project, "t").await;
    delivery
        .link_pr(Caller::Human, t, "https://github.com/acme/web/pull/9")
        .await
        .unwrap();
    Fx {
        store,
        clock,
        delivery,
        tasks,
        owner,
        project,
        task: t,
    }
}

pub async fn new_task(
    tasks: &TaskService,
    owner: &axle::service::identity::Resolved,
    project: &axle::domain::Project,
    title: &str,
) -> TaskId {
    let t = tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: project.id,
                title: title.into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    tasks.claim(owner, t.id).await.unwrap();
    t.id
}

pub fn snap(number: i64, head: &str) -> PrSnapshot {
    serde_json::from_value(serde_json::json!({
        "repo": {"forge": "github", "host": "github.com", "path": "acme/web"},
        "change": {
            "number": number, "state": "open", "draft": false, "title": "Add thing",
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

fn check(name: &str, state: CheckState) -> axle::delivery::engine::model::Check {
    axle::delivery::engine::model::Check {
        name: name.into(),
        source: None,
        state,
        required: false,
        url: None,
    }
}

fn thread(id: i64, author: &str, body: &str) -> axle::delivery::engine::model::Thread {
    serde_json::from_value(serde_json::json!({
        "resolved": false, "outdated": false, "path": "src/a.rs", "line": 4,
        "first": {"id": format!("n{id}"), "author": {"login": author, "bot": true},
                   "body": body, "created_at": "2026-12-09T09:00:00Z",
                   "url": format!("https://github.com/acme/web/pull/9#r{id}")},
        "number": id
    }))
    .unwrap()
}

impl Fx {
    pub fn projector(&self) -> Projector {
        Projector::new(self.delivery.clone(), Arc::new(Codex))
    }

    pub async fn pr(&self) -> axle::domain::TaskPr {
        self.store.task_pr(self.task).await.unwrap().unwrap()
    }

    pub async fn system_notes(&self) -> usize {
        self.store
            .task_thread(self.task)
            .await
            .unwrap()
            .iter()
            .filter(|m| m.kind == axle::domain::MessageKind::System)
            .count()
    }

    pub async fn events_of(&self, task: TaskId, kind: TaskEventKind) -> usize {
        self.store
            .task_events(task)
            .await
            .unwrap()
            .iter()
            .filter(|e| e.kind == kind)
            .count()
    }

    pub async fn events(&self, kind: TaskEventKind) -> usize {
        self.store
            .task_events(self.task)
            .await
            .unwrap()
            .iter()
            .filter(|e| e.kind == kind)
            .count()
    }
}

store_matrix!(projects_state_head_and_mergeable, |store| async move {
    let f = fx(store).await;
    let mut s = snap(9, "aaaa1111");
    s.change.merge_state = MergeState::Behind;
    let task = f.projector().project(&s, None).await.unwrap();
    assert_eq!(task.map(|t| t.id), Some(f.task));
    let pr = f.pr().await;
    assert_eq!(pr.head_sha.as_deref(), Some("aaaa1111"));
    assert_eq!(pr.head_ref.as_deref(), Some("feat/x"));
    assert_eq!(pr.base_ref.as_deref(), Some("main"));
    assert_eq!(pr.mergeable.as_deref(), Some("behind"));
    assert_eq!(pr.title.as_deref(), Some("Add thing"));
    assert_eq!(pr.state, PrState::Open);
    // A PR no task holds writes nothing.
    assert!(
        f.projector()
            .project(&snap(77, "x"), None)
            .await
            .unwrap()
            .is_none()
    );
    // Closed unmerged: the row says so (the task page shows the stall).
    s.change.state = CrState::Closed;
    f.projector().project(&s, None).await.unwrap();
    assert_eq!(f.pr().await.state, PrState::Closed);
});

store_matrix!(merge_ends_reservations, |store| async move {
    let f = fx(store).await;
    let mut s = snap(9, "aaaa1111");
    s.change.files = vec![
        serde_json::from_value(serde_json::json!(
            {"path": "src/a.rs", "additions": 1, "deletions": 0, "change": "modified"}
        ))
        .unwrap(),
    ];
    f.projector().project(&s, None).await.unwrap();
    let live = f
        .store
        .live_reservations(Some(f.project.id), T0)
        .await
        .unwrap();
    assert_eq!(live.len(), 1, "{live:?}");
    let previous = s.clone();
    s.change.state = CrState::Merged;
    s.change.merge_commit_sha = Some("cccc".into());
    s.change.merged_at = Some(T0);
    f.projector().project(&s, Some(&previous)).await.unwrap();
    let live = f
        .store
        .live_reservations(Some(f.project.id), T0)
        .await
        .unwrap();
    assert!(live.is_empty(), "{live:?}");
    let pr = f.pr().await;
    assert_eq!(pr.state, PrState::Merged);
    assert_eq!(pr.merge_commit_sha.as_deref(), Some("cccc"));
});

store_matrix!(conflict_episode_once_per_head, |store| async move {
    let f = fx(store).await;
    let mut s = snap(9, "aaaa1111");
    s.change.merge_state = MergeState::Conflict;
    f.projector().project(&s, None).await.unwrap();
    f.projector().project(&s, Some(&s.clone())).await.unwrap();
    assert_eq!(f.events(TaskEventKind::PrConflict).await, 1);
    // The projector never posts the note: that is the `conflict_note` rule's.
    assert_eq!(f.system_notes().await, 0);
    s.change.merge_state = MergeState::Clean;
    f.projector().project(&s, None).await.unwrap();
    assert_eq!(f.events(TaskEventKind::PrConflict).await, 2);
});

store_matrix!(ci_word_and_failing_since, |store| async move {
    let f = fx(store).await;
    let mut s = snap(9, "aaaa1111");
    s.checks.rollup = CheckRollup::Failing;
    s.checks.items = vec![
        check("lint", CheckState::Failing),
        check("test", CheckState::Passing),
        check("lint", CheckState::Failing),
    ];
    f.projector().project(&s, None).await.unwrap();
    let pr = f.pr().await;
    assert_eq!(pr.ci_state, CiState::Failing);
    assert_eq!(pr.ci_failing, vec!["lint".to_string()]);
    assert_eq!(pr.ci_failing_since, Some(T0));
    assert_eq!(f.system_notes().await, 0);
    s.checks.rollup = CheckRollup::Passing;
    s.checks.items = vec![check("lint", CheckState::Passing)];
    f.clock.advance(Duration::minutes(5));
    f.projector().project(&s, None).await.unwrap();
    let pr = f.pr().await;
    assert_eq!(pr.ci_state, CiState::Passing);
    assert!(pr.ci_failing.is_empty());
    assert_eq!(pr.ci_failing_since, None);
});

store_matrix!(files_once_per_head_with_renames, |store| async move {
    let f = fx(store).await;
    let mut s = snap(9, "aaaa1111");
    s.change.files = vec![
        serde_json::from_value(serde_json::json!(
            {"path": "src/new.rs", "additions": 0, "deletions": 0, "change": "renamed",
             "previous_path": "src/old.rs"}
        ))
        .unwrap(),
    ];
    f.projector().project(&s, None).await.unwrap();
    let live = f
        .store
        .live_reservations(Some(f.project.id), T0)
        .await
        .unwrap();
    assert_eq!(live.len(), 1);
    let mut paths = live[0].paths.clone();
    paths.sort();
    assert_eq!(
        paths,
        vec!["src/new.rs".to_string(), "src/old.rs".to_string()]
    );
    // The same head again (the files from the query's first page now): not re-applied.
    let mut again = s.clone();
    again.change.files.clear();
    f.projector().project(&again, Some(&s)).await.unwrap();
    let live = f
        .store
        .live_reservations(Some(f.project.id), T0)
        .await
        .unwrap();
    assert_eq!(live[0].paths.len(), 2);
});

store_matrix!(review_state_rounds_and_codex_commits, |store| async move {
    let f = fx(store).await;
    let mut s = snap(9, "bbbb2222");
    s.reviews.items = vec![
        serde_json::from_value(serde_json::json!({
            "reviewer": {"login": CODEX, "bot": true}, "access": "none",
            "verdict": "commented", "head_sha": "aaaa1111",
            "submitted_at": "2026-12-09T08:00:00Z", "comments": 1
        }))
        .unwrap(),
        serde_json::from_value(serde_json::json!({
            "reviewer": {"login": "mario", "bot": false}, "access": "owner",
            "verdict": "changes_requested", "head_sha": "bbbb2222",
            "submitted_at": "2026-12-09T08:30:00Z", "comments": 0
        }))
        .unwrap(),
    ];
    f.projector().project(&s, None).await.unwrap();
    let pr = f.pr().await;
    assert_eq!(pr.review_state, ReviewState::ChangesRequested);
    assert_eq!(pr.review_rounds, 1);
    assert_eq!(pr.review_marks.codex_commits, vec!["aaaa1111".to_string()]);
    // A second Codex round on the head.
    s.reviews.items[0].head_sha = Some("bbbb2222".into());
    f.projector().project(&s, Some(&s.clone())).await.unwrap();
    let pr = f.pr().await;
    assert_eq!(pr.review_rounds, 2);
    assert_eq!(pr.review_marks.codex_commits.len(), 2);
});

store_matrix!(stored_rounds_skip_rechecks, |store| async move {
    let f = fx(store).await;
    let review = |head: &str, at: &str, comments: i64| {
        serde_json::from_value(serde_json::json!({
            "reviewer": {"login": CODEX, "bot": true}, "access": "none",
            "verdict": "commented", "head_sha": head,
            "submitted_at": at, "comments": comments
        }))
        .unwrap()
    };
    let finding = |id: i64, sev: &str, at: &str| {
        let mut t = thread(
            id,
            CODEX,
            &format!("![{sev} Badge](https://img.shields.io/badge/{sev}-orange) **Fix it**"),
        );
        t.resolved = true;
        t.first.as_mut().unwrap().created_at =
            OffsetDateTime::parse(at, &time::format_description::well_known::Rfc3339).unwrap();
        t
    };
    // Round 1 has a P1 (counted), round 2 is clean (counted: it follows findings), and
    // round 3, after a push, has only a P3 (a re-check: it follows a clean round).
    let mut s = snap(9, "cccc3333");
    s.reviews.items = vec![
        review("aaaa1111", "2026-12-09T08:00:00Z", 1),
        review("bbbb2222", "2026-12-09T08:30:00Z", 0),
        review("cccc3333", "2026-12-09T08:50:00Z", 1),
    ];
    s.threads.items = vec![
        finding(101, "P1", "2026-12-09T08:00:01Z"),
        finding(102, "P3", "2026-12-09T08:50:00Z"),
    ];
    f.projector().project(&s, None).await.unwrap();
    let pr = f.pr().await;
    assert_eq!(pr.review_marks.codex_commits.len(), 3);
    assert_eq!(pr.review_rounds, 2);
    // Round 3's only finding is below the cutoff: the next round is a re-check, which the
    // PR keeps although round 3 was not clean.
    assert_eq!(pr.review_marks.next_counted, Some(false));
    assert!(!pr.review_marks.next_counted());
});

store_matrix!(rejected_round_lowers_stored_rounds, |store| async move {
    let f = fx(store).await;
    let review = |head: &str, at: &str| {
        serde_json::from_value(serde_json::json!({
            "reviewer": {"login": CODEX, "bot": true}, "access": "none",
            "verdict": "commented", "head_sha": head, "submitted_at": at, "comments": 1
        }))
        .unwrap()
    };
    let finding = |id: i64, at: &str| {
        let mut t = thread(
            id,
            CODEX,
            "![P1 Badge](https://img.shields.io/badge/P1-orange) **Fix it**",
        );
        t.first.as_mut().unwrap().created_at =
            OffsetDateTime::parse(at, &time::format_description::well_known::Rfc3339).unwrap();
        t
    };
    let reply = |who: &str, body: &str, at: &str| -> axle::delivery::engine::model::Comment {
        serde_json::from_value(serde_json::json!({
            "id": format!("{who}-{at}"), "author": {"login": who, "bot": who == CODEX},
            "body": body, "created_at": at, "url": null
        }))
        .unwrap()
    };
    let reject = |t: &mut axle::delivery::engine::model::Thread| {
        let r = reply(
            "octo",
            &format!("Not a bug.\n\n{}", verdict_marker("invalid")),
            "2026-12-09T09:10:00Z",
        );
        t.replies.push(r.clone());
        t.last = Some(r);
    };
    // Two counted rounds: round 1 with two P1s, round 2 (on the head) with one.
    let mut s = snap(9, "bbbb2222");
    s.reviews.items = vec![
        review("aaaa1111", "2026-12-09T08:00:00Z"),
        review("bbbb2222", "2026-12-09T08:30:00Z"),
    ];
    s.threads.items = vec![
        finding(101, "2026-12-09T08:00:01Z"),
        finding(102, "2026-12-09T08:00:02Z"),
        finding(201, "2026-12-09T08:30:01Z"),
    ];
    f.projector().project(&s, None).await.unwrap();
    assert_eq!(f.pr().await.review_rounds, 2);
    // Only some of round 1's findings rejected: still two.
    reject(&mut s.threads.items[0]);
    f.projector().project(&s, Some(&s.clone())).await.unwrap();
    assert_eq!(f.pr().await.review_rounds, 2);
    // All of them: round 2 was a re-check, the stored count says one.
    reject(&mut s.threads.items[1]);
    f.projector().project(&s, Some(&s.clone())).await.unwrap();
    let pr = f.pr().await;
    assert_eq!(pr.review_rounds, 1);
    assert!(!pr.review_marks.capped(pr.review_rounds, 2));
    // Replayed: nothing written.
    let events = f.store.task_events(f.task).await.unwrap().len();
    f.projector().project(&s, Some(&s.clone())).await.unwrap();
    assert_eq!(f.pr().await.review_rounds, 1);
    assert_eq!(f.store.task_events(f.task).await.unwrap().len(), events);
    // The reviewer answers the rejection: round 1 blocks again, two rounds.
    let again = reply(CODEX, "Still a bug.", "2026-12-09T09:20:00Z");
    s.threads.items[1].replies.push(again.clone());
    s.threads.items[1].last = Some(again);
    f.projector().project(&s, Some(&s.clone())).await.unwrap();
    let pr = f.pr().await;
    assert_eq!(pr.review_rounds, 2);
    assert!(pr.review_marks.capped(pr.review_rounds, 2));
});

store_matrix!(
    findings_recorded_answered_outdated_and_gone,
    |store| async move {
        let f = fx(store).await;
        let badge = "![P1 Badge](https://img.shields.io/badge/P1-orange) **Fix the race**";
        let mut s = snap(9, "aaaa1111");
        s.threads.items = vec![
            thread(101, CODEX, badge),
            thread(102, CODEX, badge),
            thread(103, CODEX, badge),
            thread(104, "mario", "no badge here"),
        ];
        f.projector().project(&s, None).await.unwrap();
        let found = f.store.review_findings(f.task).await.unwrap();
        assert_eq!(found.len(), 3, "{found:?}");
        assert!(found.iter().all(|x| x.state == FindingState::Open));
        assert_eq!(found[0].title, "Fix the race");
        assert_eq!(found[0].line, Some(4));
        // 101 answered by someone else; the author's own reply leaves 102 open; 103 deleted.
        s.threads.items[0].repliers = vec!["mario".into()];
        s.threads.items[1].repliers = vec![CODEX.into()];
        s.threads.items.remove(2);
        f.projector().project(&s, Some(&s.clone())).await.unwrap();
        let state = |id: i64, all: &[axle::domain::ReviewFinding]| {
            all.iter().find(|x| x.comment_id == id).unwrap().state
        };
        let found = f.store.review_findings(f.task).await.unwrap();
        assert_eq!(state(101, &found), FindingState::Answered);
        assert_eq!(state(102, &found), FindingState::Open);
        assert_eq!(state(103, &found), FindingState::Outdated);
        // Outdated once the forge no longer places it on a line.
        s.threads.items[1].outdated = true;
        f.projector().project(&s, Some(&s.clone())).await.unwrap();
        let found = f.store.review_findings(f.task).await.unwrap();
        assert_eq!(state(102, &found), FindingState::Outdated);
        // A partial thread list settles nothing as gone.
        let f2_task = new_task(&f.tasks, &f.owner, &f.project, "t2").await;
        f.delivery
            .link_pr(
                Caller::Human,
                f2_task,
                "https://github.com/acme/web/pull/10",
            )
            .await
            .unwrap();
        let mut s2 = snap(10, "dddd");
        s2.threads.items = vec![thread(201, CODEX, badge)];
        f.projector().project(&s2, None).await.unwrap();
        s2.threads.items.clear();
        s2.threads.complete = false;
        f.projector().project(&s2, Some(&s2.clone())).await.unwrap();
        let found = f.store.review_findings(f2_task).await.unwrap();
        assert_eq!(found[0].state, FindingState::Open);
    }
);

store_matrix!(
    one_pr_failing_does_not_stop_the_others,
    |store| async move {
        // A done task's PR still projects its own row; a PR of another task is unaffected.
        let f = fx(store).await;
        let other = new_task(&f.tasks, &f.owner, &f.project, "t2").await;
        f.delivery
            .link_pr(Caller::Human, other, "https://github.com/acme/web/pull/10")
            .await
            .unwrap();
        let p = f.projector();
        let bad = {
            let mut s = snap(10, "x");
            s.repo.path = "not a repo".into();
            s
        };
        assert!(p.project(&bad, None).await.unwrap().is_none());
        p.project(&snap(9, "aaaa1111"), None).await.unwrap();
        p.project(&snap(10, "eeee"), None).await.unwrap();
        let rows = f.store.task_prs(&[f.task, other]).await.unwrap();
        assert!(rows.iter().all(|r| r.head_sha.is_some()), "{rows:?}");
        let t = f.store.get_task(f.task).await.unwrap().unwrap();
        assert_eq!(t.status, TaskStatus::Claimed);
    }
);

// ---------------------------------------------------------------- fallback match, stacks

use axle::delivery::engine::forge::{
    Capabilities, Forge, KnownHead, KnownHeads, ObserveError, RecentChange, RepoObservation,
};
use axle::delivery::engine::handle::EngineHandle;
use axle::delivery::engine::model::{ForgeKind, ForgeRepo};
use axle::delivery::engine::observe::Observer;
use axle::domain::short_id;

fn repo() -> ForgeRepo {
    ForgeRepo {
        forge: ForgeKind::Github,
        host: "github.com".into(),
        path: "acme/web".into(),
    }
}

fn recent(number: i64, branch: &str, title: &str, open: bool) -> RecentChange {
    RecentChange {
        number,
        title: title.into(),
        source_branch: branch.into(),
        open,
        draft: false,
        author_bot: false,
    }
}

/// Open PRs, one-by-one reads and a recent list, all scripted.
#[derive(Default)]
pub struct ScriptedForge {
    pub open: std::sync::Mutex<Vec<PrSnapshot>>,
    pub ones: std::sync::Mutex<Vec<PrSnapshot>>,
    pub recent: std::sync::Mutex<Vec<RecentChange>>,
    pub contains: std::sync::Mutex<Option<bool>>,
    /// Scoped `contains` results, matched against `(commit, target)`.
    pub contains_results:
        std::sync::Mutex<std::collections::VecDeque<(String, String, Option<bool>)>>,
    /// The ordered arguments passed to `contains`.
    pub contains_log: std::sync::Mutex<Vec<(String, String)>>,
    /// `contains` fails with a transient error.
    pub contains_fails: std::sync::Mutex<bool>,
    /// `observe_one` of this number fails with a transient error.
    pub fail_one: std::sync::Mutex<Option<i64>>,
    /// `observe_one` of this number panics.
    pub panic_one: std::sync::Mutex<Option<i64>>,
}

#[async_trait::async_trait]
impl Forge for ScriptedForge {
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
            snapshots: self.open.lock().unwrap().clone(),
            truncated: false,
            stopped: None,
        })
    }
    async fn observe_one(
        &self,
        _repo: &ForgeRepo,
        number: i64,
        _known: Option<&KnownHead>,
    ) -> Result<Option<PrSnapshot>, ObserveError> {
        if *self.fail_one.lock().unwrap() == Some(number) {
            return Err(ObserveError::Transient("boom".into()));
        }
        if *self.panic_one.lock().unwrap() == Some(number) {
            panic!("observe_one panicked");
        }
        let all: Vec<PrSnapshot> = self
            .ones
            .lock()
            .unwrap()
            .iter()
            .chain(self.open.lock().unwrap().iter())
            .cloned()
            .collect();
        Ok(all.into_iter().find(|s| s.change.number == number))
    }
    async fn recent_changes(
        &self,
        _repo: &ForgeRepo,
    ) -> Result<Option<Vec<RecentChange>>, ObserveError> {
        Ok(Some(self.recent.lock().unwrap().clone()))
    }
    async fn contains(
        &self,
        _repo: &ForgeRepo,
        commit: &str,
        target: &str,
    ) -> Result<Option<bool>, ObserveError> {
        self.contains_log
            .lock()
            .unwrap()
            .push((commit.to_string(), target.to_string()));
        if *self.contains_fails.lock().unwrap() {
            return Err(ObserveError::Transient("compare failed".into()));
        }
        let mut results = self.contains_results.lock().unwrap();
        if results
            .front()
            .is_some_and(|(expected_commit, expected_target, _)| {
                expected_commit == commit && expected_target == target
            })
        {
            return Ok(results.pop_front().unwrap().2);
        }
        Ok(*self.contains.lock().unwrap())
    }
}

impl Fx {
    pub fn observer(&self, forge: Arc<ScriptedForge>, handle: EngineHandle) -> Observer {
        Observer::new(
            self.store.clone(),
            self.clock.clone(),
            forge.clone(),
            Arc::new(|_| {}),
        )
        .with_projector(Arc::new(
            self.projector().with_handle(handle).with_forge(forge),
        ))
    }

    pub async fn drain(&self, obs: &Observer) {
        axle::delivery::engine::queue::enqueue_reconcile(
            &*self.store,
            "github.com",
            self.clock.now(),
        )
        .await
        .unwrap();
        obs.drain(2, Duration::minutes(10)).await;
    }

    pub async fn unlinked_task(&self, title: &str) -> TaskId {
        new_task(&self.tasks, &self.owner, &self.project, title).await
    }
}

store_matrix!(branch_match_links, |store| async move {
    let f = fx(store).await;
    let t = f.unlinked_task("u").await;
    let branch = format!("feat/axl-{}-thing", short_id(t));
    f.projector()
        .link_recent(&repo(), &[recent(30, &branch, "x", true)])
        .await
        .unwrap();
    let prs = f.store.task_prs(&[t]).await.unwrap();
    assert_eq!(prs.len(), 1);
    assert_eq!(prs[0].number, Some(30));
});

store_matrix!(
    title_match_links_only_a_task_without_pr,
    |store| async move {
        let f = fx(store).await;
        let t = f.unlinked_task("u").await;
        let title = format!("Fix it ({})", short_id(t));
        // A merged PR matched by title links a task without a PR.
        f.projector()
            .link_recent(&repo(), &[recent(31, "other", &title, false)])
            .await
            .unwrap();
        assert_eq!(f.store.task_prs(&[t]).await.unwrap().len(), 1);
        // A title match never adds to a task that holds a PR.
        let title = format!("More ({})", short_id(f.task));
        f.projector()
            .link_recent(&repo(), &[recent(32, "other2", &title, true)])
            .await
            .unwrap();
        assert_eq!(f.store.task_prs(&[f.task]).await.unwrap().len(), 1);
        // A branch match adds an open stacked PR to it.
        let branch = format!("feat/axl-{}-two", short_id(f.task));
        f.projector()
            .link_recent(&repo(), &[recent(33, &branch, "x", true)])
            .await
            .unwrap();
        assert_eq!(f.store.task_prs(&[f.task]).await.unwrap().len(), 2);
    }
);

store_matrix!(two_matches_become_candidates, |store| async move {
    let f = fx(store).await;
    let t = f.unlinked_task("u").await;
    let h = EngineHandle::new();
    let sid = short_id(t);
    f.projector()
        .with_handle(h.clone())
        .link_recent(
            &repo(),
            &[
                recent(40, &format!("a-{sid}"), "x", true),
                recent(41, "b", &format!("y {sid}"), true),
            ],
        )
        .await
        .unwrap();
    assert!(f.store.task_prs(&[t]).await.unwrap().is_empty());
    let c = h.candidates(t);
    assert_eq!(c.iter().map(|c| c.number).collect::<Vec<_>>(), vec![40, 41]);
});

store_matrix!(fallback_never_replaces_a_link, |store| async move {
    let f = fx(store).await;
    let t = f.unlinked_task("u").await;
    // PR 9 belongs to the fixture's task; a match by `t`'s id does not move it.
    f.projector()
        .link_recent(
            &repo(),
            &[recent(9, &format!("x-{}", short_id(t)), "x", true)],
        )
        .await
        .unwrap();
    assert!(f.store.task_prs(&[t]).await.unwrap().is_empty());
    assert_eq!(
        f.store.task_prs(&[f.task]).await.unwrap()[0].number,
        Some(9)
    );
});

store_matrix!(fallback_link_then_projects, |store| async move {
    let f = fx(store).await;
    let t = f.unlinked_task("u").await;
    let forge = Arc::new(ScriptedForge::default());
    let branch = format!("feat/axl-{}", short_id(t));
    let mut s = snap(50, "ffff");
    s.change.source_branch = branch.clone();
    s.change.state = CrState::Merged;
    s.change.merge_commit_sha = Some("mmmm".into());
    *forge.ones.lock().unwrap() = vec![s];
    *forge.recent.lock().unwrap() = vec![recent(50, &branch, "x", false)];
    let obs = f.observer(forge, EngineHandle::new());
    f.drain(&obs).await;
    let pr = &f.store.task_prs(&[t]).await.unwrap()[0];
    assert_eq!(pr.state, PrState::Merged);
    assert_eq!(pr.merge_commit_sha.as_deref(), Some("mmmm"));
});

store_matrix!(
    cross_task_stack_parent_set_and_cleared,
    |store| async move {
        let f = fx(store).await;
        let child = f.unlinked_task("child").await;
        f.delivery
            .link_pr(Caller::Human, child, "https://github.com/acme/web/pull/12")
            .await
            .unwrap();
        let forge = Arc::new(ScriptedForge::default());
        let mut parent = snap(9, "pppp");
        parent.change.source_branch = "feat/parent".into();
        let mut kid = snap(12, "kkkk");
        kid.change.source_branch = "feat/child".into();
        kid.change.target_branch = "feat/parent".into();
        *forge.open.lock().unwrap() = vec![parent.clone(), kid.clone()];
        let obs = f.observer(forge.clone(), EngineHandle::new());
        f.drain(&obs).await;
        // The first pass writes the parent's head branch; the parent is found from the rows.
        f.drain(&obs).await;
        let row = &f.store.task_prs(&[child]).await.unwrap()[0];
        assert_eq!(row.stacked_on, Some((f.task, 9)));
        kid.change.target_branch = "main".into();
        *forge.open.lock().unwrap() = vec![parent, kid];
        f.clock.advance(Duration::minutes(11));
        f.drain(&obs).await;
        let row = &f.store.task_prs(&[child]).await.unwrap()[0];
        assert_eq!(row.stacked_on, None);
    }
);

// ---------------------------------------------------------------- restack, retarget notices

impl Fx {
    async fn notes_titled(&self, task: TaskId, prefix: &str) -> Vec<String> {
        self.store
            .task_thread(task)
            .await
            .unwrap()
            .iter()
            .filter(|m| m.subject.as_deref().is_some_and(|s| s.starts_with(prefix)))
            .map(|m| m.body.clone())
            .collect()
    }

    /// PR 9 (the fixture's task) on `feat/parent` and PR 12 (a second task) stacked on it.
    async fn stack(&self) -> (TaskId, Arc<ScriptedForge>, PrSnapshot, PrSnapshot) {
        let child = self.unlinked_task("child").await;
        self.delivery
            .link_pr(Caller::Human, child, "https://github.com/acme/web/pull/12")
            .await
            .unwrap();
        let forge = Arc::new(ScriptedForge::default());
        let mut parent = snap(9, "pppp1111");
        parent.change.source_branch = "feat/parent".into();
        let mut kid = snap(12, "kkkk1111");
        kid.change.source_branch = "feat/child".into();
        kid.change.target_branch = "feat/parent".into();
        *forge.open.lock().unwrap() = vec![parent.clone(), kid.clone()];
        (child, forge, parent, kid)
    }

    /// PRs 9 → 12 → 15 → 18: two ownerless carried branches between the parent and owner.
    async fn carried_stack(
        &self,
    ) -> (
        TaskId,
        Arc<ScriptedForge>,
        PrSnapshot,
        PrSnapshot,
        PrSnapshot,
        PrSnapshot,
    ) {
        let a_task = self.ownerless_task().await;
        self.delivery
            .link_pr(Caller::Human, a_task, "https://github.com/acme/web/pull/12")
            .await
            .unwrap();
        let b_task = self.ownerless_task().await;
        self.delivery
            .link_pr(Caller::Human, b_task, "https://github.com/acme/web/pull/15")
            .await
            .unwrap();
        let owner = self.unlinked_task("carrier").await;
        self.delivery
            .link_pr(Caller::Human, owner, "https://github.com/acme/web/pull/18")
            .await
            .unwrap();

        let mut parent = snap(9, "pppp1111");
        parent.change.source_branch = "feat/parent".into();
        let mut a = snap(12, "aaaa1111");
        a.change.source_branch = "feat/a".into();
        a.change.target_branch = "feat/parent".into();
        let mut b = snap(15, "bbbb1111");
        b.change.source_branch = "feat/b".into();
        b.change.target_branch = "feat/a".into();
        let mut carrier = snap(18, "cccc1111");
        carrier.change.source_branch = "feat/carrier".into();
        carrier.change.target_branch = "feat/b".into();
        let forge = Arc::new(ScriptedForge::default());
        *forge.open.lock().unwrap() = vec![parent.clone(), a.clone(), b.clone(), carrier.clone()];
        (owner, forge, parent, a, b, carrier)
    }

    /// A task nobody holds.
    async fn ownerless_task(&self) -> TaskId {
        self.tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: self.project.id,
                    title: "ownerless".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
            .id
    }

    async fn next_drain(&self, obs: &Observer) {
        self.clock.advance(Duration::minutes(11));
        self.drain(obs).await;
    }
}

store_matrix!(
    force_pushed_parent_notes_its_child_once,
    |store| async move {
        let f = fx(store).await;
        let (child, forge, mut parent, kid) = f.stack().await;
        let obs = f.observer(forge.clone(), EngineHandle::new());
        f.drain(&obs).await;
        parent.change.head_sha = "pppp2222".into();
        *forge.open.lock().unwrap() = vec![parent.clone(), kid.clone()];
        *forge.contains.lock().unwrap() = Some(false);
        f.next_drain(&obs).await;
        f.next_drain(&obs).await;
        let notes = f
            .notes_titled(child, "Restack PR #12 after parent PR #9")
            .await;
        assert_eq!(notes.len(), 1, "{notes:?}");
        // The restack touches only the immediate child: the rewritten parent's branch and
        // the branches above are never rebased or pushed from the child owner's clone.
        assert!(
            notes[0].contains(
                "`git fetch origin && { git cat-file -e pppp1111 || git fetch origin pppp1111; } && git switch feat/child && git merge --ff-only origin/feat/child && git rebase --onto \
                 origin/feat/parent pppp1111 && git push --force-with-lease origin feat/child`"
            ),
            "{}",
            notes[0]
        );
        assert!(!notes[0].contains("gh stack push"), "{}", notes[0]);
        assert!(!notes[0].contains("switch feat/parent"), "{}", notes[0]);
        assert_eq!(f.events_of(child, TaskEventKind::Restack).await, 1);
        let row = &f.store.task_prs(&[child]).await.unwrap()[0];
        assert_eq!(row.restack_sha.as_deref(), Some("pppp2222"));
        // The parent's row moved on to the new head.
        assert_eq!(f.pr().await.head_sha.as_deref(), Some("pppp2222"));
    }
);

store_matrix!(
    a_second_rewrite_before_the_child_moves_keeps_its_upstream,
    |store| async move {
        // 9 is force-pushed twice while 12 still sits on 9's first head: the second note
        // restacks 12 from that head, not from the intermediate one it never contained.
        let f = fx(store).await;
        let (child, forge, mut parent, kid) = f.stack().await;
        let obs = f.observer(forge.clone(), EngineHandle::new());
        f.drain(&obs).await;
        *forge.contains.lock().unwrap() = Some(false);
        for head in ["pppp2222", "pppp3333"] {
            parent.change.head_sha = head.into();
            *forge.open.lock().unwrap() = vec![parent.clone(), kid.clone()];
            f.next_drain(&obs).await;
        }
        let notes = f
            .notes_titled(
                child,
                "Restack PR #12 after parent PR #9 was force-pushed to pppp3333",
            )
            .await;
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].contains("git rebase --onto origin/feat/parent pppp1111 &&"),
            "{}",
            notes[0]
        );
    }
);

store_matrix!(
    a_second_rewrite_uses_the_newest_parent_tip_in_the_child_history,
    |store| async move {
        let f = fx(store).await;
        let (child, forge, mut parent, mut kid) = f.stack().await;
        let obs = f.observer(forge.clone(), EngineHandle::new());
        f.drain(&obs).await;
        *forge.contains.lock().unwrap() = Some(false);

        parent.change.head_sha = "pppp2222".into();
        *forge.open.lock().unwrap() = vec![parent.clone(), kid.clone()];
        f.next_drain(&obs).await;
        assert_eq!(
            f.notes_titled(
                child,
                "Restack PR #12 after parent PR #9 was force-pushed to pppp2222"
            )
            .await
            .len(),
            1
        );

        // The child receives an ordinary commit on top of its original base. It has not
        // incorporated pppp2222, even though that was the latest parent head seen so far.
        kid.change.head_sha = "kkkk2222".into();
        parent.change.head_sha = "pppp3333".into();
        *forge.open.lock().unwrap() = vec![parent, kid];
        *forge.contains_results.lock().unwrap() = std::collections::VecDeque::from([
            ("pppp2222".into(), "kkkk2222".into(), Some(false)),
            ("pppp1111".into(), "kkkk2222".into(), Some(true)),
        ]);
        f.next_drain(&obs).await;

        let notes = f
            .notes_titled(
                child,
                "Restack PR #12 after parent PR #9 was force-pushed to pppp3333",
            )
            .await;
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].contains("Parent PR #9 (`feat/parent`) was force-pushed from `pppp2222`"),
            "{}",
            notes[0]
        );
        assert!(
            notes[0].contains("git rebase --onto origin/feat/parent pppp1111 &&"),
            "{}",
            notes[0]
        );
    }
);

store_matrix!(
    a_child_rebased_elsewhere_still_gets_a_note,
    |store| async move {
        let f = fx(store).await;
        let (child, forge, mut parent, mut kid) = f.stack().await;
        let obs = f.observer(forge.clone(), EngineHandle::new());
        f.drain(&obs).await;
        *forge.contains.lock().unwrap() = Some(false);

        parent.change.head_sha = "pppp2222".into();
        *forge.open.lock().unwrap() = vec![parent.clone(), kid.clone()];
        f.next_drain(&obs).await;

        // The child moved onto a base holding none of the parent's recorded tips.
        kid.change.head_sha = "kkkk2222".into();
        parent.change.head_sha = "pppp3333".into();
        *forge.open.lock().unwrap() = vec![parent, kid];
        f.next_drain(&obs).await;

        let notes = f
            .notes_titled(
                child,
                "Restack PR #12 after parent PR #9 was force-pushed to pppp3333",
            )
            .await;
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].contains("there is no safe command"),
            "{}",
            notes[0]
        );
        assert!(!notes[0].contains("git rebase --onto"), "{}", notes[0]);
    }
);

store_matrix!(
    force_pushed_parent_notes_each_child_bottom_up,
    |store| async move {
        // 9 ← 12 (task `child`) ← 15 (task `grand`): a force-push of 9 tells only 12's
        // owner; 15's owner is told once 12 is pushed again, and each pushes only its own
        // branch, never the one below it.
        let f = fx(store).await;
        let (child, forge, mut parent, mut kid) = f.stack().await;
        let grand = f.unlinked_task("grand").await;
        f.delivery
            .link_pr(Caller::Human, grand, "https://github.com/acme/web/pull/15")
            .await
            .unwrap();
        let mut top = snap(15, "gggg1111");
        top.change.source_branch = "feat/grand".into();
        top.change.target_branch = "feat/child".into();
        *forge.open.lock().unwrap() = vec![parent.clone(), kid.clone(), top.clone()];
        let obs = f.observer(forge.clone(), EngineHandle::new());
        f.drain(&obs).await;
        parent.change.head_sha = "pppp2222".into();
        *forge.open.lock().unwrap() = vec![parent.clone(), kid.clone(), top.clone()];
        *forge.contains.lock().unwrap() = Some(false);
        f.next_drain(&obs).await;
        let notes = f
            .notes_titled(child, "Restack PR #12 after parent PR #9")
            .await;
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].contains("git push --force-with-lease origin feat/child`"),
            "{}",
            notes[0]
        );
        assert!(!notes[0].contains("feat/grand"), "{}", notes[0]);
        assert!(f.notes_titled(grand, "Restack").await.is_empty());
        assert_eq!(f.events_of(grand, TaskEventKind::Restack).await, 0);
        // 12's owner restacks and force-pushes 12: now 15's owner is told.
        kid.change.head_sha = "kkkk2222".into();
        *forge.open.lock().unwrap() = vec![parent, kid, top];
        f.next_drain(&obs).await;
        f.next_drain(&obs).await;
        let notes = f
            .notes_titled(grand, "Restack PR #15 after parent PR #12")
            .await;
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].contains(
                "`git fetch origin && { git cat-file -e kkkk1111 || git fetch origin kkkk1111; } && git switch feat/grand && git merge --ff-only origin/feat/grand && git rebase --onto \
                 origin/feat/child kkkk1111 && git push --force-with-lease origin feat/grand`"
            ),
            "{}",
            notes[0]
        );
        assert_eq!(f.events_of(grand, TaskEventKind::Restack).await, 1);
        assert_eq!(
            f.notes_titled(child, "Restack").await.len(),
            1,
            "12's owner is not told again"
        );
    }
);

store_matrix!(
    force_pushed_parent_passes_an_ownerless_child_up,
    |store| async move {
        // 9 ← 12 (a task nobody holds) ← 15 (task `grand`), and 13 (nobody holds it either)
        // also on 12: nobody would push 12, so 15's owner is told at once and restacks 12
        // with its own branch; 13 has the lower number but reaches no owner.
        let f = fx(store).await;
        let middle = f.ownerless_task().await;
        f.delivery
            .link_pr(Caller::Human, middle, "https://github.com/acme/web/pull/12")
            .await
            .unwrap();
        let side = f.ownerless_task().await;
        f.delivery
            .link_pr(Caller::Human, side, "https://github.com/acme/web/pull/13")
            .await
            .unwrap();
        let mut leaf = snap(13, "ssss1111");
        leaf.change.source_branch = "feat/side".into();
        leaf.change.target_branch = "feat/child".into();
        let grand = f.unlinked_task("grand").await;
        f.delivery
            .link_pr(Caller::Human, grand, "https://github.com/acme/web/pull/15")
            .await
            .unwrap();
        let forge = Arc::new(ScriptedForge::default());
        let mut parent = snap(9, "pppp1111");
        parent.change.source_branch = "feat/parent".into();
        let mut kid = snap(12, "kkkk1111");
        kid.change.source_branch = "feat/child".into();
        kid.change.target_branch = "feat/parent".into();
        let mut top = snap(15, "gggg1111");
        top.change.source_branch = "feat/grand".into();
        top.change.target_branch = "feat/child".into();
        *forge.open.lock().unwrap() = vec![parent.clone(), kid.clone(), top.clone(), leaf.clone()];
        let obs = f.observer(forge.clone(), EngineHandle::new());
        f.drain(&obs).await;
        parent.change.head_sha = "pppp2222".into();
        *forge.open.lock().unwrap() = vec![parent.clone(), kid.clone(), top.clone(), leaf.clone()];
        *forge.contains.lock().unwrap() = Some(false);
        f.next_drain(&obs).await;
        f.next_drain(&obs).await;
        assert!(f.notes_titled(middle, "Restack").await.is_empty());
        assert!(f.notes_titled(side, "Restack").await.is_empty());
        let notes = f
            .notes_titled(grand, "Restack PR #15 after parent PR #9")
            .await;
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].contains(
                "`git fetch origin && { git cat-file -e pppp1111 || git fetch origin pppp1111; } && git switch feat/child && git merge --ff-only \
                 origin/feat/child && git rebase --onto origin/feat/parent pppp1111 && git push \
                 --force-with-lease origin feat/child && git switch feat/grand && git merge \
                 --ff-only origin/feat/grand && git rebase --onto feat/child kkkk1111 && git \
                 push --force-with-lease origin feat/grand`"
            ),
            "{}",
            notes[0]
        );
        assert!(
            notes[0].contains("`feat/child` between yours"),
            "{}",
            notes[0]
        );
        assert_eq!(f.events_of(grand, TaskEventKind::Restack).await, 1);
        // 15's owner pushes 12 as told: 15 is not told again about its own step, but 13
        // (on 12, nothing above it) gets its note in its own thread.
        kid.change.head_sha = "kkkk2222".into();
        *forge.open.lock().unwrap() = vec![parent.clone(), kid.clone(), top.clone(), leaf.clone()];
        *forge.contains_results.lock().unwrap() =
            std::collections::VecDeque::from([("pppp2222".into(), "kkkk2222".into(), Some(true))]);
        f.next_drain(&obs).await;
        f.next_drain(&obs).await;
        assert!(
            f.notes_titled(grand, "Restack PR #15 after parent PR #12")
                .await
                .is_empty()
        );
        assert_eq!(f.events_of(grand, TaskEventKind::Restack).await, 2);
        assert_eq!(
            f.notes_titled(side, "Restack PR #13 after parent PR #12")
                .await
                .len(),
            1
        );
        // Only once: a later rewrite of 12 is news to 15's owner.
        kid.change.head_sha = "kkkk3333".into();
        *forge.open.lock().unwrap() = vec![parent, kid, top, leaf];
        *forge.contains_results.lock().unwrap() = std::collections::VecDeque::from([
            ("kkkk2222".into(), "gggg1111".into(), Some(false)),
            ("kkkk1111".into(), "gggg1111".into(), Some(true)),
        ]);
        f.next_drain(&obs).await;
        f.next_drain(&obs).await;
        assert_eq!(
            f.notes_titled(grand, "Restack PR #15 after parent PR #12")
                .await
                .len(),
            1
        );
    }
);

store_matrix!(
    carried_branches_pushed_out_of_order_stay_quiet,
    |store| async move {
        // 9 ← 12 (ownerless) ← 13 (ownerless) ← 15 (task `grand`): 15's owner carries 12 and
        // 13. Its push of 13 is observed before its push of 12; neither is news to it.
        let f = fx(store).await;
        for (task, n) in [
            (f.ownerless_task().await, 12),
            (f.ownerless_task().await, 13),
        ] {
            f.delivery
                .link_pr(
                    Caller::Human,
                    task,
                    &format!("https://github.com/acme/web/pull/{n}"),
                )
                .await
                .unwrap();
        }
        let grand = f.unlinked_task("grand").await;
        f.delivery
            .link_pr(Caller::Human, grand, "https://github.com/acme/web/pull/15")
            .await
            .unwrap();
        let forge = Arc::new(ScriptedForge::default());
        let mut parent = snap(9, "pppp1111");
        parent.change.source_branch = "feat/parent".into();
        let mut a = snap(12, "aaaa1111");
        a.change.source_branch = "feat/a".into();
        a.change.target_branch = "feat/parent".into();
        let mut b = snap(13, "bbbb1111");
        b.change.source_branch = "feat/b".into();
        b.change.target_branch = "feat/a".into();
        let mut top = snap(15, "gggg1111");
        top.change.source_branch = "feat/grand".into();
        top.change.target_branch = "feat/b".into();
        let open = |p: &PrSnapshot, a: &PrSnapshot, b: &PrSnapshot, t: &PrSnapshot| {
            vec![p.clone(), a.clone(), b.clone(), t.clone()]
        };
        *forge.open.lock().unwrap() = open(&parent, &a, &b, &top);
        let obs = f.observer(forge.clone(), EngineHandle::new());
        f.drain(&obs).await;
        parent.change.head_sha = "pppp2222".into();
        *forge.open.lock().unwrap() = open(&parent, &a, &b, &top);
        *forge.contains.lock().unwrap() = Some(false);
        f.next_drain(&obs).await;
        let notes = f.notes_titled(grand, "Restack").await;
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].contains("git push --force-with-lease origin feat/a &&"),
            "{}",
            notes[0]
        );
        assert!(
            notes[0].contains("git push --force-with-lease origin feat/b &&"),
            "{}",
            notes[0]
        );
        // 13's push is projected first, then 12's.
        *forge.contains_results.lock().unwrap() = std::collections::VecDeque::from([
            ("aaaa1111".into(), "bbbb2222".into(), Some(true)),
            ("pppp2222".into(), "aaaa2222".into(), Some(true)),
        ]);
        b.change.head_sha = "bbbb2222".into();
        *forge.open.lock().unwrap() = open(&parent, &a, &b, &top);
        f.next_drain(&obs).await;
        a.change.head_sha = "aaaa2222".into();
        *forge.open.lock().unwrap() = open(&parent, &a, &b, &top);
        f.next_drain(&obs).await;
        f.next_drain(&obs).await;
        let notes = f.notes_titled(grand, "Restack").await;
        assert_eq!(notes.len(), 1, "{notes:?}");
    }
);

store_matrix!(
    force_pushed_parent_notes_an_ownerless_leaf_in_its_thread,
    |store| async move {
        // 9 ← 12 (a task nobody holds, nothing above it): the note waits in 12's thread
        // for whoever claims the task.
        let f = fx(store).await;
        let middle = f.ownerless_task().await;
        f.delivery
            .link_pr(Caller::Human, middle, "https://github.com/acme/web/pull/12")
            .await
            .unwrap();
        let forge = Arc::new(ScriptedForge::default());
        let mut parent = snap(9, "pppp1111");
        parent.change.source_branch = "feat/parent".into();
        let mut kid = snap(12, "kkkk1111");
        kid.change.source_branch = "feat/child".into();
        kid.change.target_branch = "feat/parent".into();
        *forge.open.lock().unwrap() = vec![parent.clone(), kid.clone()];
        let obs = f.observer(forge.clone(), EngineHandle::new());
        f.drain(&obs).await;
        parent.change.head_sha = "pppp2222".into();
        *forge.open.lock().unwrap() = vec![parent, kid];
        *forge.contains.lock().unwrap() = Some(false);
        f.next_drain(&obs).await;
        let notes = f
            .notes_titled(middle, "Restack PR #12 after parent PR #9")
            .await;
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert_eq!(f.events_of(middle, TaskEventKind::Restack).await, 1);
    }
);

store_matrix!(
    a_carrier_on_the_new_parent_head_still_gets_the_carried_note,
    |store| async move {
        let f = fx(store).await;
        let (owner, forge, mut parent, a, b, carrier) = f.carried_stack().await;
        let obs = f.observer(forge.clone(), EngineHandle::new());
        f.drain(&obs).await;
        *forge.contains.lock().unwrap() = Some(false);

        // 18 already contains 9's new head, but ownerless 12 and 15 do not.
        parent.change.head_sha = "pppp2222".into();
        *forge.open.lock().unwrap() = vec![parent, a, b, carrier];
        *forge.contains_results.lock().unwrap() =
            std::collections::VecDeque::from([("pppp2222".into(), "cccc1111".into(), Some(true))]);
        f.next_drain(&obs).await;

        assert_eq!(
            f.notes_titled(owner, "Restack PR #18 after parent PR #9")
                .await
                .len(),
            1
        );
    }
);

store_matrix!(
    third_party_rewrite_of_carried_branch_notifies_its_carrier,
    |store| async move {
        let f = fx(store).await;
        let (owner, forge, mut parent, mut a, b, carrier) = f.carried_stack().await;
        let obs = f.observer(forge.clone(), EngineHandle::new());
        f.drain(&obs).await;

        // The first note tells 18's owner to carry ownerless branches 12 and 15.
        parent.change.head_sha = "pppp2222".into();
        *forge.open.lock().unwrap() = vec![parent.clone(), a.clone(), b.clone(), carrier.clone()];
        *forge.contains.lock().unwrap() = Some(false);
        f.next_drain(&obs).await;
        assert_eq!(
            f.notes_titled(owner, "Restack PR #18 after parent PR #9")
                .await
                .len(),
            1
        );

        // A third party rewrites branch 12 without rebasing it onto 9's new head.
        a.change.head_sha = "aaaa3333".into();
        *forge.open.lock().unwrap() = vec![parent.clone(), a.clone(), b.clone(), carrier.clone()];
        *forge.contains_results.lock().unwrap() =
            std::collections::VecDeque::from([("pppp2222".into(), "aaaa3333".into(), Some(false))]);
        f.next_drain(&obs).await;

        assert_eq!(
            f.notes_titled(owner, "Restack PR #18 after parent PR #12")
                .await
                .len(),
            1
        );
        assert!(
            forge
                .contains_log
                .lock()
                .unwrap()
                .contains(&("pppp2222".into(), "aaaa3333".into()))
        );
    }
);

store_matrix!(
    carried_branch_rewrite_on_new_base_suppresses_duplicate_note,
    |store| async move {
        let f = fx(store).await;
        let (owner, forge, mut parent, mut a, b, carrier) = f.carried_stack().await;
        let obs = f.observer(forge.clone(), EngineHandle::new());
        f.drain(&obs).await;

        parent.change.head_sha = "pppp2222".into();
        *forge.open.lock().unwrap() = vec![parent.clone(), a.clone(), b.clone(), carrier.clone()];
        *forge.contains.lock().unwrap() = Some(false);
        f.next_drain(&obs).await;

        // This rewrite of branch 12 does contain the current head of its base, branch 9.
        a.change.head_sha = "aaaa2222".into();
        *forge.open.lock().unwrap() = vec![parent, a, b, carrier];
        *forge.contains_results.lock().unwrap() =
            std::collections::VecDeque::from([("pppp2222".into(), "aaaa2222".into(), Some(true))]);
        f.next_drain(&obs).await;

        assert!(
            f.notes_titled(owner, "Restack PR #18 after parent PR #12")
                .await
                .is_empty()
        );
        assert!(
            forge
                .contains_log
                .lock()
                .unwrap()
                .contains(&("pppp2222".into(), "aaaa2222".into()))
        );
    }
);

store_matrix!(
    reverse_order_carried_rebases_use_each_current_base,
    |store| async move {
        let f = fx(store).await;
        let (owner, forge, mut parent, mut a, mut b, mut carrier) = f.carried_stack().await;
        let obs = f.observer(forge.clone(), EngineHandle::new());
        f.drain(&obs).await;

        // Force-pushing 9 tells 18's owner to carry branches 12 and 15.
        parent.change.head_sha = "pppp2222".into();
        *forge.open.lock().unwrap() = vec![carrier.clone(), b.clone(), a.clone(), parent.clone()];
        *forge.contains.lock().unwrap() = Some(false);
        f.next_drain(&obs).await;
        assert_eq!(
            f.notes_titled(owner, "Restack PR #18 after parent PR #9")
                .await
                .len(),
            1
        );

        // The carrier rebases both ownerless branches and its own branch in one batch. The
        // forge returns newest-first, opposite the required base-before-descendant order.
        a.change.head_sha = "aaaa2222".into();
        b.change.head_sha = "bbbb2222".into();
        carrier.change.head_sha = "cccc2222".into();
        *forge.open.lock().unwrap() = vec![carrier, b, a, parent];
        *forge.contains_results.lock().unwrap() = std::collections::VecDeque::from([
            ("pppp2222".into(), "aaaa2222".into(), Some(true)),
            ("aaaa2222".into(), "bbbb2222".into(), Some(true)),
        ]);
        f.next_drain(&obs).await;

        assert_eq!(
            f.notes_titled(owner, "Restack PR #18 after parent PR #9")
                .await
                .len(),
            1
        );
        assert!(
            f.notes_titled(owner, "Restack PR #18 after parent PR #12")
                .await
                .is_empty()
        );
        assert!(
            f.notes_titled(owner, "Restack PR #18 after parent PR #15")
                .await
                .is_empty()
        );
        let queries = forge.contains_log.lock().unwrap();
        let a_on_parent = queries
            .iter()
            .position(|q| q == &("pppp2222".into(), "aaaa2222".into()))
            .unwrap();
        let b_on_a = queries
            .iter()
            .position(|q| q == &("aaaa2222".into(), "bbbb2222".into()))
            .unwrap();
        assert!(a_on_parent < b_on_a, "{queries:?}");
    }
);

store_matrix!(
    restack_after_a_failed_containment_read_is_retried,
    |store| async move {
        // The containment read fails once: the row stays at the old head. The snapshot is
        // stored already, so the next pass sees it unchanged; the upkeep is still due by the
        // row, and the leaf is told then.
        let f = fx(store).await;
        let (child, forge, mut parent, kid) = f.stack().await;
        let obs = f.observer(forge.clone(), EngineHandle::new());
        f.drain(&obs).await;
        parent.change.head_sha = "pppp2222".into();
        *forge.open.lock().unwrap() = vec![parent.clone(), kid.clone()];
        *forge.contains_fails.lock().unwrap() = true;
        f.next_drain(&obs).await;
        assert!(f.notes_titled(child, "Restack").await.is_empty());
        assert_eq!(f.pr().await.head_sha.as_deref(), Some("pppp1111"));
        *forge.contains_fails.lock().unwrap() = false;
        *forge.contains.lock().unwrap() = Some(false);
        f.next_drain(&obs).await;
        let notes = f
            .notes_titled(child, "Restack PR #12 after parent PR #9")
            .await;
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert_eq!(f.pr().await.head_sha.as_deref(), Some("pppp2222"));
    }
);

store_matrix!(
    a_child_already_based_on_the_new_parent_head_completes_projection,
    |store| async move {
        let f = fx(store).await;
        let (child, forge, mut parent, mut kid) = f.stack().await;
        let obs = f.observer(forge.clone(), EngineHandle::new());
        f.drain(&obs).await;
        *forge.contains.lock().unwrap() = Some(false);

        parent.change.head_sha = "pppp2222".into();
        *forge.open.lock().unwrap() = vec![parent.clone(), kid.clone()];
        f.next_drain(&obs).await;
        assert_eq!(
            f.notes_titled(
                child,
                "Restack PR #12 after parent PR #9 was force-pushed to pppp2222"
            )
            .await
            .len(),
            1
        );

        // Before the next poll, the child owner rebases directly onto the parent's second
        // force-push. Its current head contains pppp3333, though it contains neither the old
        // nor intermediate parent tip.
        parent.change.head_sha = "pppp3333".into();
        kid.change.head_sha = "aaaa3333".into();
        *forge.open.lock().unwrap() = vec![parent.clone(), kid.clone()];
        forge.contains_results.lock().unwrap().push_back((
            "pppp3333".into(),
            "aaaa3333".into(),
            Some(true),
        ));
        f.next_drain(&obs).await;

        assert!(
            f.notes_titled(
                child,
                "Restack PR #12 after parent PR #9 was force-pushed to pppp3333"
            )
            .await
            .is_empty()
        );
        assert_eq!(f.pr().await.head_sha.as_deref(), Some("pppp3333"));
        let row = &f.store.task_prs(&[child]).await.unwrap()[0];
        assert_eq!(row.restack_sha.as_deref(), Some("pppp3333"));
        assert_eq!(f.events_of(child, TaskEventKind::Restack).await, 2);
    }
);

store_matrix!(
    files_apply_when_an_observed_pr_is_linked_later,
    |store| async move {
        // PR 12 was observed before any task held it; linked later, its next projection (same
        // head, the stored snapshot unchanged) still reserves its files.
        let f = fx(store).await;
        let mut s = snap(12, "cccc1111");
        s.change.source_branch = "feat/late".into();
        s.change.files = vec![
            serde_json::from_value(serde_json::json!(
                {"path": "src/late.rs", "additions": 1, "deletions": 0, "change": "modified"}
            ))
            .unwrap(),
        ];
        assert!(f.projector().project(&s, None).await.unwrap().is_none());
        let t = f.unlinked_task("late").await;
        f.delivery
            .link_pr(Caller::Human, t, "https://github.com/acme/web/pull/12")
            .await
            .unwrap();
        f.projector().project(&s, Some(&s)).await.unwrap();
        let live = f
            .store
            .live_reservations(Some(f.project.id), T0)
            .await
            .unwrap();
        assert!(
            live.iter()
                .any(|r| r.task.id == t && r.paths == vec!["src/late.rs".to_string()]),
            "{live:?}"
        );
    }
);

// ---------------------------------------------------------------- auto-restack

use axle::delivery::engine::auto_restack::{
    ChildCommit, Overlay, RestackAsk, RestackPlan, Restacker,
};

/// A restacker whose plan is scripted; it records what was applied.
#[derive(Default)]
struct FakeRestacker {
    plan: std::sync::Mutex<Option<RestackPlan>>,
    plans: std::sync::Mutex<usize>,
    /// `(branch, lease head, new parent)` of each apply.
    applied: std::sync::Mutex<Vec<(String, String, String)>>,
    /// The push fails with this class (after it is recorded in `applied`).
    push_err: std::sync::Mutex<Option<String>>,
}

#[async_trait::async_trait]
impl Restacker for FakeRestacker {
    async fn plan(&self, _ask: &RestackAsk<'_>) -> Result<RestackPlan, String> {
        *self.plans.lock().unwrap() += 1;
        self.plan
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| "server".into())
    }
    async fn build(
        &self,
        _ask: &RestackAsk<'_>,
        _commits: &[ChildCommit],
        _overlay: &[Overlay],
    ) -> Result<String, String> {
        Ok("kkkk9999".into())
    }
    async fn push(&self, ask: &RestackAsk<'_>, head: &str) -> Result<(), String> {
        assert_eq!(head, "kkkk9999");
        self.applied.lock().unwrap().push((
            ask.branch.into(),
            ask.child_head.into(),
            ask.new_parent.into(),
        ));
        self.push_err.lock().unwrap().clone().map_or(Ok(()), Err)
    }
}

fn clean_plan() -> RestackPlan {
    RestackPlan::Clean {
        commits: vec![ChildCommit {
            sha: "kkkk1111".into(),
            tree: "tree".into(),
            message: "m".into(),
            author: serde_json::json!({}),
            parents: 1,
            paths: vec!["src/child.rs".into()],
        }],
        overlay: vec![],
    }
}

impl Fx {
    fn restack_observer(&self, forge: Arc<ScriptedForge>, r: Arc<FakeRestacker>) -> Observer {
        Observer::new(
            self.store.clone(),
            self.clock.clone(),
            forge.clone(),
            Arc::new(|_| {}),
        )
        .with_projector(Arc::new(
            self.projector().with_forge(forge).with_restacker(r),
        ))
    }

    async fn auto_restack(&self, mode: &str) {
        axle::service::settings::set(
            &*self.store,
            self.clock.now(),
            axle::settings::SettingScope::Project(self.project.id),
            "delivery.auto_restack",
            &serde_json::json!(mode),
        )
        .await
        .unwrap();
    }

    /// `stack`, with the child's head branch in the parent's repository (`Some(false)`), in
    /// a fork (`Some(true)`) or not known (`None`).
    async fn same_repo_stack(
        &self,
        cross: Option<bool>,
    ) -> (TaskId, Arc<ScriptedForge>, PrSnapshot, PrSnapshot) {
        let (child, forge, parent, mut kid) = self.stack().await;
        kid.change.cross_repository = cross;
        *forge.open.lock().unwrap() = vec![parent.clone(), kid.clone()];
        (child, forge, parent, kid)
    }

    async fn restack_log(&self) -> Vec<axle::store::EngineAction> {
        self.store
            .list_engine_actions(&axle::store::EngineActionFilter {
                rule: Some("auto_restack".into()),
                include_terminal_skips: true,
                ..Default::default()
            })
            .await
            .unwrap()
    }
}

store_matrix!(
    auto_restack_on_pushes_a_clean_child_and_says_so,
    |store| async move {
        let f = fx(store).await;
        f.auto_restack("on").await;
        let (child, forge, mut parent, kid) = f.same_repo_stack(Some(false)).await;
        let r = Arc::new(FakeRestacker::default());
        *r.plan.lock().unwrap() = Some(clean_plan());
        let obs = f.restack_observer(forge.clone(), r.clone());
        f.drain(&obs).await;
        parent.change.head_sha = "pppp2222".into();
        *forge.open.lock().unwrap() = vec![parent, kid];
        *forge.contains.lock().unwrap() = Some(false);
        f.next_drain(&obs).await;
        f.next_drain(&obs).await;
        assert_eq!(
            *r.applied.lock().unwrap(),
            [(
                "feat/child".to_string(),
                "kkkk1111".to_string(),
                "pppp2222".to_string()
            )]
        );
        let done = f
            .notes_titled(child, "Restacked #12 onto #9's new head")
            .await;
        assert_eq!(done.len(), 1, "{done:?}");
        assert!(
            done[0].contains("`feat/child` is now `kkkk999`"),
            "{}",
            done[0]
        );
        assert!(f.notes_titled(child, "Restack PR #12").await.is_empty());
        let row = &f.store.task_prs(&[child]).await.unwrap()[0];
        assert_eq!(row.restack_sha.as_deref(), Some("pppp2222"));
        // The intent before the push, then the push.
        let log = f.restack_log().await;
        assert_eq!(log.len(), 2, "{log:?}");
        assert_eq!(log[0].mode, axle::store::ActionMode::Live);
        assert_eq!(log[0].outcome, axle::store::ActionOutcome::Done);
        assert_eq!(log[1].outcome, axle::store::ActionOutcome::Pending);
        assert_eq!(log[1].detail["pushed"], "kkkk9999");
    }
);

store_matrix!(
    auto_restack_falls_back_to_the_note_on_a_conflict,
    |store| async move {
        let f = fx(store).await;
        f.auto_restack("on").await;
        let (child, forge, mut parent, kid) = f.same_repo_stack(Some(false)).await;
        let r = Arc::new(FakeRestacker::default());
        *r.plan.lock().unwrap() = Some(RestackPlan::Fallback(
            "the PR and the parent's rewrite both change `src/a.rs`".into(),
        ));
        let obs = f.restack_observer(forge.clone(), r.clone());
        f.drain(&obs).await;
        parent.change.head_sha = "pppp2222".into();
        *forge.open.lock().unwrap() = vec![parent, kid];
        *forge.contains.lock().unwrap() = Some(false);
        f.next_drain(&obs).await;
        assert!(r.applied.lock().unwrap().is_empty());
        assert_eq!(f.notes_titled(child, "Restack PR #12").await.len(), 1);
        assert!(f.notes_titled(child, "Restacked").await.is_empty());
        let log = f.restack_log().await;
        assert_eq!(log[0].outcome, axle::store::ActionOutcome::Skipped);
        assert!(log[0].reason.contains("src/a.rs"), "{}", log[0].reason);
    }
);

store_matrix!(
    auto_restack_failure_falls_back_to_the_note,
    |store| async move {
        let f = fx(store).await;
        f.auto_restack("on").await;
        let (child, forge, mut parent, kid) = f.same_repo_stack(Some(false)).await;
        // No scripted plan: the check fails.
        let r = Arc::new(FakeRestacker::default());
        let obs = f.restack_observer(forge.clone(), r.clone());
        f.drain(&obs).await;
        parent.change.head_sha = "pppp2222".into();
        *forge.open.lock().unwrap() = vec![parent, kid];
        *forge.contains.lock().unwrap() = Some(false);
        f.next_drain(&obs).await;
        assert!(r.applied.lock().unwrap().is_empty());
        assert_eq!(f.notes_titled(child, "Restack PR #12").await.len(), 1);
        let log = f.restack_log().await;
        assert_eq!(log[0].outcome, axle::store::ActionOutcome::Failed);
        assert_eq!(log[0].error_class.as_deref(), Some("server"));
    }
);

store_matrix!(
    auto_restack_never_pushes_over_an_unseen_child_head,
    |store| async move {
        let f = fx(store).await;
        f.auto_restack("on").await;
        let (child, forge, mut parent, mut kid) = f.same_repo_stack(Some(false)).await;
        let r = Arc::new(FakeRestacker::default());
        *r.plan.lock().unwrap() = Some(clean_plan());
        let obs = f.restack_observer(forge.clone(), r.clone());
        f.drain(&obs).await;
        // The child moved in the same read: its row still holds the head Axle last saw.
        parent.change.head_sha = "pppp2222".into();
        kid.change.head_sha = "kkkk2222".into();
        *forge.open.lock().unwrap() = vec![parent, kid];
        *forge.contains.lock().unwrap() = Some(false);
        f.next_drain(&obs).await;
        assert!(r.applied.lock().unwrap().is_empty());
        assert_eq!(*r.plans.lock().unwrap(), 0);
        assert_eq!(f.notes_titled(child, "Restack PR #12").await.len(), 1);
        let log = f.restack_log().await;
        assert!(log[0].reason.contains("moved since"), "{}", log[0].reason);
    }
);

store_matrix!(
    auto_restack_shadow_records_and_pushes_nothing,
    |store| async move {
        // No setting: shadow is the default.
        let f = fx(store).await;
        let (child, forge, mut parent, kid) = f.same_repo_stack(Some(false)).await;
        let r = Arc::new(FakeRestacker::default());
        *r.plan.lock().unwrap() = Some(clean_plan());
        let obs = f.restack_observer(forge.clone(), r.clone());
        f.drain(&obs).await;
        parent.change.head_sha = "pppp2222".into();
        *forge.open.lock().unwrap() = vec![parent, kid];
        *forge.contains.lock().unwrap() = Some(false);
        f.next_drain(&obs).await;
        assert!(r.applied.lock().unwrap().is_empty());
        assert_eq!(f.notes_titled(child, "Restack PR #12").await.len(), 1);
        let log = f.restack_log().await;
        assert_eq!(log.len(), 1, "{log:?}");
        assert_eq!(log[0].mode, axle::store::ActionMode::Shadow);
        assert_eq!(log[0].outcome, axle::store::ActionOutcome::Pending);
        assert!(
            log[0].reason.starts_with("would restack #12"),
            "{}",
            log[0].reason
        );
        assert_eq!(*r.plans.lock().unwrap(), 1);
    }
);

store_matrix!(
    auto_restack_tells_the_owner_after_a_push_whose_note_was_lost,
    |store| async move {
        let f = fx(store).await;
        f.auto_restack("on").await;
        let (child, forge, mut parent, kid) = f.same_repo_stack(Some(false)).await;
        let r = Arc::new(FakeRestacker::default());
        *r.plan.lock().unwrap() = Some(clean_plan());
        let obs = f.restack_observer(forge.clone(), r.clone());
        f.drain(&obs).await;
        // An earlier pass pushed and logged it, then failed before the note.
        let detail = serde_json::json!({"pushed": "kkkk9999"});
        let key = axle::store::PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: "acme/web".into(),
            number: 12,
        };
        f.store
            .record_engine_action(&axle::store::EngineActionWrite {
                key: &key,
                head_sha: "kkkk1111",
                rule: "auto_restack",
                task_id: Some(child.as_uuid()),
                decision: axle::store::DecisionKind::Action,
                action_kind: Some("restack"),
                idempotency_key: Some("auto_restack:https://github.com/acme/web/pull/12:pppp2222"),
                reason: "pushed",
                mode: axle::store::ActionMode::Live,
                outcome: axle::store::ActionOutcome::Done,
                error_class: None,
                credential: None,
                detail: &detail,
                source: None,
                now: f.clock.now(),
            })
            .await
            .unwrap();
        parent.change.head_sha = "pppp2222".into();
        *forge.open.lock().unwrap() = vec![parent, kid];
        *forge.contains.lock().unwrap() = Some(false);
        f.next_drain(&obs).await;
        assert!(r.applied.lock().unwrap().is_empty());
        let done = f
            .notes_titled(child, "Restacked #12 onto #9's new head")
            .await;
        assert_eq!(done.len(), 1, "{done:?}");
        assert!(f.notes_titled(child, "Restack PR #12").await.is_empty());
    }
);

store_matrix!(
    auto_restack_tells_the_owner_after_a_push_logged_only_as_intent,
    |store| async move {
        let f = fx(store).await;
        f.auto_restack("on").await;
        let (child, forge, mut parent, mut kid) = f.same_repo_stack(Some(false)).await;
        let r = Arc::new(FakeRestacker::default());
        *r.plan.lock().unwrap() = Some(clean_plan());
        let obs = f.restack_observer(forge.clone(), r.clone());
        f.drain(&obs).await;
        // An earlier pass logged its intent and pushed, then stopped before logging the push.
        let detail = serde_json::json!({"pushed": "kkkk9999"});
        let key = axle::store::PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: "acme/web".into(),
            number: 12,
        };
        f.store
            .record_engine_action(&axle::store::EngineActionWrite {
                key: &key,
                head_sha: "kkkk1111",
                rule: "auto_restack",
                task_id: Some(child.as_uuid()),
                decision: axle::store::DecisionKind::Action,
                action_kind: Some("restack"),
                idempotency_key: Some("auto_restack:https://github.com/acme/web/pull/12:pppp2222"),
                reason: "pushed",
                mode: axle::store::ActionMode::Live,
                outcome: axle::store::ActionOutcome::Pending,
                error_class: None,
                credential: None,
                detail: &detail,
                source: None,
                now: f.clock.now(),
            })
            .await
            .unwrap();
        parent.change.head_sha = "pppp2222".into();
        // The child is now at the pushed head.
        kid.change.head_sha = "kkkk9999".into();
        *forge.open.lock().unwrap() = vec![parent, kid];
        *forge.contains.lock().unwrap() = Some(false);
        f.next_drain(&obs).await;
        assert!(r.applied.lock().unwrap().is_empty());
        let done = f
            .notes_titled(child, "Restacked #12 onto #9's new head")
            .await;
        assert_eq!(done.len(), 1, "{done:?}");
        assert!(f.notes_titled(child, "Restack PR #12").await.is_empty());
    }
);

/// A child whose head branch is in a fork (or not known to be in the parent's repository)
/// is never planned or pushed: it gets the restack note.
async fn unconfirmed_child_gets_the_note(store: Arc<dyn Store>, cross: Option<bool>) {
    let f = fx(store).await;
    f.auto_restack("on").await;
    let (child, forge, mut parent, kid) = f.same_repo_stack(cross).await;
    let r = Arc::new(FakeRestacker::default());
    *r.plan.lock().unwrap() = Some(clean_plan());
    let obs = f.restack_observer(forge.clone(), r.clone());
    f.drain(&obs).await;
    parent.change.head_sha = "pppp2222".into();
    *forge.open.lock().unwrap() = vec![parent, kid];
    *forge.contains.lock().unwrap() = Some(false);
    f.next_drain(&obs).await;
    assert_eq!(*r.plans.lock().unwrap(), 0);
    assert!(r.applied.lock().unwrap().is_empty());
    assert_eq!(f.notes_titled(child, "Restack PR #12").await.len(), 1);
    let log = f.restack_log().await;
    assert!(log[0].reason.contains("not confirmed"), "{}", log[0].reason);
}

store_matrix!(auto_restack_never_writes_a_fork_child, |store| async move {
    unconfirmed_child_gets_the_note(store, Some(true)).await;
});

store_matrix!(
    auto_restack_never_writes_an_unknown_child,
    |store| async move {
        unconfirmed_child_gets_the_note(store, None).await;
    }
);

store_matrix!(
    auto_restack_waits_out_an_unanswered_push,
    |store| async move {
        let f = fx(store).await;
        f.auto_restack("on").await;
        let (child, forge, mut parent, mut kid) = f.same_repo_stack(Some(false)).await;
        let r = Arc::new(FakeRestacker::default());
        *r.plan.lock().unwrap() = Some(clean_plan());
        *r.push_err.lock().unwrap() = Some("unreachable".into());
        let obs = f.restack_observer(forge.clone(), r.clone());
        f.drain(&obs).await;
        parent.change.head_sha = "pppp2222".into();
        *forge.open.lock().unwrap() = vec![parent.clone(), kid.clone()];
        *forge.contains.lock().unwrap() = Some(false);
        f.next_drain(&obs).await;
        // No answer: neither note nor claim while it may have landed.
        assert_eq!(r.applied.lock().unwrap().len(), 1);
        assert!(f.notes_titled(child, "Restack").await.is_empty());
        let row = &f.store.task_prs(&[child]).await.unwrap()[0];
        assert_eq!(row.restack_sha, None);
        // It had landed: the next pass sees the child at the pushed head and says so.
        kid.change.head_sha = "kkkk9999".into();
        *forge.open.lock().unwrap() = vec![parent, kid];
        f.next_drain(&obs).await;
        assert_eq!(
            f.notes_titled(child, "Restacked #12 onto #9's new head")
                .await
                .len(),
            1
        );
        assert!(f.notes_titled(child, "Restack PR #12").await.is_empty());
        assert_eq!(r.applied.lock().unwrap().len(), 1);
    }
);

store_matrix!(fast_forward_parent_is_quiet, |store| async move {
    let f = fx(store).await;
    let (child, forge, mut parent, kid) = f.stack().await;
    let obs = f.observer(forge.clone(), EngineHandle::new());
    f.drain(&obs).await;
    parent.change.head_sha = "pppp2222".into();
    parent.change.commits = vec![
        serde_json::from_value(serde_json::json!(
            {"sha": "pppp1111", "authors": []}
        ))
        .unwrap(),
    ];
    *forge.open.lock().unwrap() = vec![parent.clone(), kid.clone()];
    f.next_drain(&obs).await;
    // Not in the commits read, but the forge says the new head contains it.
    parent.change.head_sha = "pppp3333".into();
    parent.change.commits.clear();
    *forge.open.lock().unwrap() = vec![parent, kid];
    *forge.contains.lock().unwrap() = Some(true);
    f.next_drain(&obs).await;
    assert!(f.notes_titled(child, "Restack").await.is_empty());
    assert_eq!(f.pr().await.head_sha.as_deref(), Some("pppp3333"));
});

store_matrix!(unreadable_containment_retries_later, |store| async move {
    let f = fx(store).await;
    let (child, forge, mut parent, kid) = f.stack().await;
    let obs = f.observer(forge.clone(), EngineHandle::new());
    f.drain(&obs).await;
    parent.change.head_sha = "pppp2222".into();
    *forge.open.lock().unwrap() = vec![parent, kid];
    // `contains` unsupported: nothing is told and the row moves on.
    *forge.contains.lock().unwrap() = None;
    f.next_drain(&obs).await;
    assert!(f.notes_titled(child, "Restack").await.is_empty());
    assert_eq!(f.pr().await.head_sha.as_deref(), Some("pppp2222"));
});

store_matrix!(github_retargeted_child_is_told_once, |store| async move {
    let f = fx(store).await;
    let (child, forge, mut parent, mut kid) = f.stack().await;
    let obs = f.observer(forge.clone(), EngineHandle::new());
    f.drain(&obs).await;
    parent.change.state = CrState::Merged;
    parent.change.merge_commit_sha = Some("mmmm".into());
    parent.change.merged_at = Some(T0);
    parent.change.merge_method = Some(axle::delivery::engine::model::MergeMethod::MergeCommit);
    kid.change.target_branch = "main".into();
    *forge.open.lock().unwrap() = vec![kid.clone()];
    *forge.ones.lock().unwrap() = vec![parent];
    f.next_drain(&obs).await;
    f.next_drain(&obs).await;
    let notes = f
        .notes_titled(child, "Stacked PR #12 retargeted after parent PR #9 merged")
        .await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].starts_with("Parent PR merged; PR #12 now targets `main`."),
        "{}",
        notes[0]
    );
    assert!(notes[0].contains("no rebase is needed"), "{}", notes[0]);
});

store_matrix!(health_token_and_project_scopes, |store| async move {
    use axle::delivery::engine::project::TOKEN_SCOPE;
    use axle::domain::HealthState;
    let f = fx(store).await;
    let p = f.projector();
    let health = |scope: String| {
        let store = f.store.clone();
        async move {
            store
                .github_health()
                .await
                .unwrap()
                .into_iter()
                .find(|h| h.scope == scope)
                .map(|h| h.state)
        }
    };
    p.report_health(
        &repo(),
        Some(&ObserveError::RateLimited {
            until: T0 + Duration::minutes(5),
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        health(TOKEN_SCOPE.into()).await,
        Some(HealthState::RateLimited)
    );
    p.report_health(&repo(), Some(&ObserveError::NotFound))
        .await
        .unwrap();
    assert_eq!(
        health(f.project.id.to_string()).await,
        Some(HealthState::NoAccess)
    );
    assert_eq!(
        health(TOKEN_SCOPE.into()).await,
        Some(HealthState::RateLimited)
    );
    // A suspended App installation concerns its repos' projects, not the source.
    p.report_health(&repo(), None).await.unwrap();
    p.report_health(
        &repo(),
        Some(&ObserveError::Credential {
            class: "installation_suspended",
            message: "suspended".into(),
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        health(f.project.id.to_string()).await,
        Some(HealthState::Rejected)
    );
    assert_eq!(health(TOKEN_SCOPE.into()).await, Some(HealthState::Ok));
    p.report_health(
        &repo(),
        Some(&ObserveError::InvalidCredential {
            credential: "AXL_GITHUB_TOKEN".into(),
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        health(TOKEN_SCOPE.into()).await,
        Some(HealthState::Rejected)
    );
    p.report_health(&repo(), None).await.unwrap();
    assert_eq!(health(TOKEN_SCOPE.into()).await, Some(HealthState::Ok));
    assert_eq!(
        health(f.project.id.to_string()).await,
        Some(HealthState::Ok)
    );
});

store_matrix!(
    a_failing_linked_read_still_projects_the_open_prs,
    |store| async move {
        let f = fx(store).await;
        // PR 9 is open (read with the repository); PR 11 is linked, not open, and its own read
        // fails: the item fails, but PR 9's row and files are written.
        let other = f.unlinked_task("other").await;
        f.delivery
            .link_pr(Caller::Human, other, "https://github.com/acme/web/pull/11")
            .await
            .unwrap();
        let forge = Arc::new(ScriptedForge::default());
        let mut s = snap(9, "aaaa1111");
        s.change.files = vec![
            serde_json::from_value(serde_json::json!(
                {"path": "src/a.rs", "additions": 1, "deletions": 0, "change": "modified"}
            ))
            .unwrap(),
        ];
        *forge.open.lock().unwrap() = vec![s];
        *forge.fail_one.lock().unwrap() = Some(11);
        let obs = f.observer(forge, EngineHandle::new());
        f.drain(&obs).await;
        assert_eq!(f.pr().await.head_sha.as_deref(), Some("aaaa1111"));
        let live = f
            .store
            .live_reservations(Some(f.project.id), T0)
            .await
            .unwrap();
        assert_eq!(live.len(), 1, "{live:?}");
    }
);

store_matrix!(
    a_panicking_linked_read_still_projects_and_counts_as_failed,
    |store| async move {
        let f = fx(store).await;
        // PR 9 is open and stored with the repository; PR 11's linked read panics. The
        // panic fails the item (counted, retried), and PR 9's row is projected all the same.
        let other = f.unlinked_task("other").await;
        f.delivery
            .link_pr(Caller::Human, other, "https://github.com/acme/web/pull/11")
            .await
            .unwrap();
        let forge = Arc::new(ScriptedForge::default());
        *forge.open.lock().unwrap() = vec![snap(9, "aaaa1111")];
        *forge.panic_one.lock().unwrap() = Some(11);
        let obs = f.observer(forge, EngineHandle::new());
        axle::delivery::engine::queue::enqueue_reconcile(&*f.store, "github.com", f.clock.now())
            .await
            .unwrap();
        assert_eq!(obs.drain(2, Duration::minutes(10)).await, (0, 1));
        assert_eq!(f.pr().await.head_sha.as_deref(), Some("aaaa1111"));
    }
);

store_matrix!(
    a_store_error_after_the_upserts_still_projects,
    |store| async move {
        use common::pausing_store::PausingStore;
        let ps = PausingStore::new(store);
        let f = fx(ps.clone()).await;
        // PR 9 is read and stored with the repository; reading the linked set then fails.
        // The stored snapshot reaches the row all the same: a retry finds its head stored
        // and would not project it again.
        let forge = Arc::new(ScriptedForge::default());
        *forge.open.lock().unwrap() = vec![snap(9, "aaaa1111")];
        let obs = f.observer(forge, EngineHandle::new());
        ps.fail_once("delivery_in_flight");
        f.drain(&obs).await;
        assert!(
            ps.calls("delivery_in_flight") >= 1,
            "the linked set was read"
        );
        assert_eq!(f.pr().await.head_sha.as_deref(), Some("aaaa1111"));
    }
);

// A PR observed before it was linked, then read alone (a webhook hint) at the same head:
// the re-read is stored again (a newer `taken_at`), so it is projected onto the new
// link's row although nothing in it changed.
store_matrix!(
    unchanged_snapshot_is_projected_after_a_late_link,
    |store| async move {
        let f = fx(store).await;
        let t = f.unlinked_task("late").await;
        let forge = Arc::new(ScriptedForge::default());
        *forge.open.lock().unwrap() = vec![snap(50, "llll")];
        let obs = f.observer(forge.clone(), EngineHandle::new());
        f.drain(&obs).await;
        f.delivery
            .link_pr(Caller::Human, t, "https://github.com/acme/web/pull/50")
            .await
            .unwrap();
        axle::delivery::engine::hints::enqueue_hints(
            &*f.store,
            &repo(),
            &[axle::delivery::engine::webhook::WebhookHint::Pr(50)],
            None,
            f.clock.now(),
        )
        .await
        .unwrap();
        obs.drain(2, Duration::minutes(10)).await;
        let row = &f.store.task_prs(&[t]).await.unwrap()[0];
        assert_eq!(row.head_sha.as_deref(), Some("llll"));
    }
);

// The files read failed, so the first projection reserved the query's first page (no
// rename sources); the retry at the same head lists them all. The full list is applied
// although neither the head nor the target moved, and only once: the same listed list
// (an oversized PR's cut one included) is not applied again on later passes.
store_matrix!(
    listed_files_replace_a_first_page_at_the_same_head,
    |store| async move {
        let f = fx(store).await;
        let file = |path: &str, previous: Option<&str>| {
            serde_json::from_value(serde_json::json!(
                {"path": path, "additions": 1, "deletions": 0, "change": "modified",
                 "previous_path": previous}
            ))
            .unwrap()
        };
        let paths = || async {
            let live = f
                .store
                .live_reservations(Some(f.project.id), T0)
                .await
                .unwrap();
            let mut p = live
                .iter()
                .flat_map(|r| r.paths.clone())
                .collect::<Vec<_>>();
            p.sort();
            p
        };
        let mut page = snap(9, "aaaa1111");
        page.change.files = vec![file("src/a.rs", None), file("src/new.rs", None)];
        f.projector().project(&page, None).await.unwrap();
        assert_eq!(paths().await, vec!["src/a.rs", "src/new.rs"]);
        let mut listed = page.clone();
        listed.change.files = vec![
            file("src/a.rs", None),
            file("src/new.rs", Some("src/old.rs")),
        ];
        listed.change.files_listed = true;
        listed.change.files_complete = false;
        f.projector().project(&listed, Some(&page)).await.unwrap();
        assert_eq!(paths().await, vec!["src/a.rs", "src/new.rs", "src/old.rs"]);
        let events = f.events(TaskEventKind::PrPaths).await;
        f.projector().project(&listed, Some(&listed)).await.unwrap();
        f.projector().project(&listed, Some(&page)).await.unwrap();
        assert_eq!(
            f.events(TaskEventKind::PrPaths).await,
            events,
            "applied once"
        );
        // A stand-in at the same head never replaces the listed list.
        f.projector().project(&page, Some(&listed)).await.unwrap();
        assert_eq!(paths().await, vec!["src/a.rs", "src/new.rs", "src/old.rs"]);
    }
);

// A listed list naming the same files as the first page it follows still records that it
// was applied, so it is not applied again on every pass.
store_matrix!(same_set_listed_is_recorded_once, |store| async move {
    let f = fx(store).await;
    let mut page = snap(9, "aaaa1111");
    page.change.files = vec![
        serde_json::from_value(serde_json::json!(
            {"path": "src/a.rs", "additions": 1, "deletions": 0, "change": "modified"}
        ))
        .unwrap(),
    ];
    f.projector().project(&page, None).await.unwrap();
    assert_eq!(f.events(TaskEventKind::PrPaths).await, 1);
    let mut listed = page.clone();
    listed.change.files_listed = true;
    f.projector().project(&listed, Some(&page)).await.unwrap();
    assert_eq!(f.events(TaskEventKind::PrPaths).await, 2);
    f.projector().project(&listed, Some(&page)).await.unwrap();
    assert_eq!(f.events(TaskEventKind::PrPaths).await, 2);
});

// A PR seen merged (a webhook) before it was linked: later passes do not read it again,
// but the new link's row, still open, gets the stored merged state.
store_matrix!(
    cached_merge_is_projected_after_a_late_link,
    |store| async move {
        let f = fx(store).await;
        let t = f.unlinked_task("late").await;
        let forge = Arc::new(ScriptedForge::default());
        let mut merged = snap(50, "mmmm");
        merged.change.state = CrState::Merged;
        merged.change.merge_commit_sha = Some("c50".into());
        merged.change.merged_at = Some(T0);
        *forge.ones.lock().unwrap() = vec![merged];
        let obs = f.observer(forge.clone(), EngineHandle::new());
        axle::delivery::engine::hints::enqueue_hints(
            &*f.store,
            &repo(),
            &[axle::delivery::engine::webhook::WebhookHint::Pr(50)],
            None,
            f.clock.now(),
        )
        .await
        .unwrap();
        obs.drain(2, Duration::minutes(10)).await;
        f.delivery
            .link_pr(Caller::Human, t, "https://github.com/acme/web/pull/50")
            .await
            .unwrap();
        assert_eq!(
            f.store.task_prs(&[t]).await.unwrap()[0].state,
            PrState::Open
        );
        f.drain(&obs).await;
        let row = &f.store.task_prs(&[t]).await.unwrap()[0];
        assert_eq!(row.state, PrState::Merged);
        assert_eq!(row.merge_commit_sha.as_deref(), Some("c50"));
    }
);

// A snapshot stored but never projected (the item failed between the two): the next pass
// reads the same head, and the upsert takes it again (`taken_at` at least the stored one),
// so it is projected then. Nothing is lost to an "unchanged" snapshot.
store_matrix!(
    a_stored_unprojected_snapshot_is_projected_next_pass,
    |store| async move {
        let f = fx(store).await;
        let forge = Arc::new(ScriptedForge::default());
        *forge.open.lock().unwrap() = vec![snap(9, "aaaa1111")];
        let bare = Observer::new(
            f.store.clone(),
            f.clock.clone(),
            forge.clone(),
            Arc::new(|_| {}),
        );
        f.drain(&bare).await;
        assert!(f.store.pr_snapshot(&repo().key(9)).await.unwrap().is_some());
        assert_eq!(f.pr().await.head_sha, None, "stored, not projected");
        let obs = f.observer(forge, EngineHandle::new());
        f.drain(&obs).await;
        assert_eq!(f.pr().await.head_sha.as_deref(), Some("aaaa1111"));
    }
);

store_matrix!(projects_the_merge_queue_entry, |store| async move {
    use axle::delivery::engine::merge_queue::{MergeQueueView, QueueEntry, QueueState};
    use axle::domain::PrQueue;
    let f = fx(store).await;
    let mut s = snap(9, "aaaa1111");
    s.merge_queue = Some(MergeQueueView {
        entry: Some(QueueEntry {
            state: QueueState::AwaitingChecks,
            position: 2,
            enqueued_at: None,
        }),
        removed: None,
    });
    f.projector().project(&s, None).await.unwrap();
    assert_eq!(
        f.pr().await.merge_queue,
        Some(PrQueue {
            state: "awaiting_checks".into(),
            position: 2,
        })
    );
    // A later snapshot that did not read the queue leaves it.
    let mut unread = snap(9, "aaaa1111");
    unread.taken_at = s.taken_at + Duration::seconds(30);
    f.projector().project(&unread, Some(&s)).await.unwrap();
    assert_eq!(f.pr().await.merge_queue.map(|q| q.position), Some(2));
    // An older snapshot projected late does not overwrite it.
    let mut older = snap(9, "aaaa1111");
    older.taken_at = s.taken_at - Duration::minutes(5);
    older.merge_queue = Some(MergeQueueView {
        entry: None,
        removed: None,
    });
    f.projector().project(&older, None).await.unwrap();
    assert_eq!(f.pr().await.merge_queue.map(|q| q.position), Some(2));
    // Dequeued in a later read: cleared.
    let mut later = older.clone();
    later.taken_at = s.taken_at + Duration::minutes(1);
    f.projector().project(&later, Some(&s)).await.unwrap();
    assert_eq!(f.pr().await.merge_queue, None);
});

// The ready-to-merge wait follows the badge's rule over the projected rows: Ready (CI
// passing, approved, merge state clean, task delivering) opens it, a push breaks it with
// no sample, and the owner's merge ends the last stretch as a sample.
store_matrix!(ready_to_merge_wait_follows_projection, |store| async move {
    use axle::delivery::engine::model::{Access, Person, Review, Verdict};
    use axle::store::{WaitKind, WaitOutcome};
    let f = fx(store).await;
    f.tasks
        .complete(
            &f.owner,
            f.task,
            axle::service::tasks::Completion {
                summary: "done".into(),
                changed_files: vec![],
                tests: vec![],
                links: vec![],
            },
        )
        .await
        .unwrap();
    let status = f.store.get_task(f.task).await.unwrap().unwrap().status;
    assert_eq!(status, TaskStatus::Delivering);
    let ready = |head: &str, at: OffsetDateTime| {
        let mut s = snap(9, head);
        s.taken_at = at;
        s.checks.rollup = CheckRollup::Passing;
        s.checks.items = vec![check("test", CheckState::Passing)];
        s.reviews.items = vec![Review {
            id: None,
            reviewer: Person {
                login: "owner".into(),
                bot: false,
            },
            access: Access::Owner,
            verdict: Verdict::Approved,
            head_sha: Some(head.into()),
            submitted_at: Some(at),
            comments: Some(0),
        }];
        s
    };
    let waits = || async {
        f.store
            .task_delivery_waits(f.task)
            .await
            .unwrap()
            .into_iter()
            .map(|w| (w.kind, w.started_at, w.ended_at, w.outcome))
            .collect::<Vec<_>>()
    };
    // Readings are dated when the stack is judged (the clock), a merge by its merge time.
    let p = f.projector();
    p.project(&ready("aaaa1111", T0), None).await.unwrap();
    assert_eq!(waits().await, [(WaitKind::ReadyToMerge, T0, None, None)]);
    // A push: CI starts again on the new head, so the stack is not ready.
    f.clock.advance(Duration::minutes(20));
    let t1 = f.clock.now();
    let mut pushed = ready("bbbb2222", t1);
    pushed.checks.rollup = CheckRollup::Pending;
    pushed.checks.items = vec![check("test", CheckState::Pending)];
    p.project(&pushed, None).await.unwrap();
    f.clock.advance(Duration::minutes(20));
    let t2 = f.clock.now();
    p.project(&ready("bbbb2222", t2), None).await.unwrap();
    let t3 = T0 + Duration::minutes(100);
    f.clock.advance(Duration::minutes(70));
    let mut merged = ready("bbbb2222", t3);
    merged.change.state = CrState::Merged;
    merged.change.merge_commit_sha = Some("cccc".into());
    merged.change.merged_at = Some(t3);
    p.project(&merged, None).await.unwrap();
    // Projected again, the merged PR changes nothing.
    p.project(&merged, None).await.unwrap();
    assert_eq!(
        waits().await,
        [
            (
                WaitKind::ReadyToMerge,
                T0,
                Some(t1),
                Some(WaitOutcome::Broken)
            ),
            (
                WaitKind::ReadyToMerge,
                t2,
                Some(t3),
                Some(WaitOutcome::Answered)
            ),
        ]
    );
});

// A PR removed from its merge queue at its current head is not Ready, as the board's badge
// says (`merge_readiness_with_blockers`): the removal ends the open stretch with no sample,
// and a push (a new head the removal does not describe) lets the stack read Ready again.
store_matrix!(
    queue_removal_at_the_head_ends_the_ready_wait,
    |store| async move {
        use axle::delivery::engine::merge_queue::{MergeQueueView, QueueRemoval};
        use axle::delivery::engine::model::{Access, Person, Review, Verdict};
        use axle::store::{SnapshotWrite, WaitKind, WaitOutcome};
        let f = fx(store).await;
        f.tasks
            .complete(
                &f.owner,
                f.task,
                axle::service::tasks::Completion {
                    summary: "done".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let ready = |head: &str, at: OffsetDateTime| {
            let mut s = snap(9, head);
            s.taken_at = at;
            s.checks.rollup = CheckRollup::Passing;
            s.checks.items = vec![check("test", CheckState::Passing)];
            s.reviews.items = vec![Review {
                id: None,
                reviewer: Person {
                    login: "owner".into(),
                    bot: false,
                },
                access: Access::Owner,
                verdict: Verdict::Approved,
                head_sha: Some(head.into()),
                submitted_at: Some(at),
                comments: Some(0),
            }];
            s
        };
        let stored = |s: PrSnapshot| {
            let store = f.store.clone();
            async move {
                let k = s.key();
                let json = s.to_json();
                store
                    .upsert_pr_snapshot(&SnapshotWrite {
                        key: &k,
                        head_sha: &s.change.head_sha,
                        base_sha: &s.change.base_sha,
                        state: s.change.state.as_str(),
                        draft: s.change.draft,
                        ci: s.checks.rollup.as_str(),
                        merge_state: s.change.merge_state.as_str(),
                        patch_hash: None,
                        snapshot: &json,
                        credential: &s.observed_with,
                        taken_at: s.taken_at,
                    })
                    .await
                    .unwrap();
            }
        };
        let waits = || async {
            f.store
                .task_delivery_waits(f.task)
                .await
                .unwrap()
                .into_iter()
                .map(|w| (w.kind, w.started_at, w.ended_at, w.outcome))
                .collect::<Vec<_>>()
        };
        let p = f.projector();
        let first = ready("aaaa1111", T0);
        stored(first.clone()).await;
        p.project(&first, None).await.unwrap();
        assert_eq!(waits().await, [(WaitKind::ReadyToMerge, T0, None, None)]);
        // Removed from the queue at this head: everything else on the rows still reads Ready.
        f.clock.advance(Duration::minutes(10));
        let t1 = f.clock.now();
        let mut removed = ready("aaaa1111", t1);
        removed.merge_queue = Some(MergeQueueView {
            entry: None,
            removed: Some(QueueRemoval {
                id: "RFMQE_1".into(),
                at: t1,
                reason: Some("CI_FAILURE".into()),
                head_sha: Some("aaaa1111".into()),
                failed_jobs: vec![],
                failed_test: None,
                group_sha: None,
                run_url: None,
            }),
        });
        stored(removed.clone()).await;
        p.project(&removed, Some(&first)).await.unwrap();
        let broken = (
            WaitKind::ReadyToMerge,
            T0,
            Some(t1),
            Some(WaitOutcome::Broken),
        );
        assert_eq!(waits().await, [broken]);
        // Read again at the same head: still removed, nothing opens.
        f.clock.advance(Duration::minutes(5));
        let mut again = removed.clone();
        again.taken_at = f.clock.now();
        stored(again.clone()).await;
        p.project(&again, Some(&removed)).await.unwrap();
        assert_eq!(waits().await, [broken]);
        // A push: the removal no longer describes the head, so the new head reads Ready.
        f.clock.advance(Duration::minutes(5));
        let t2 = f.clock.now();
        let mut pushed = ready("bbbb2222", t2);
        pushed.merge_queue = again.merge_queue.clone();
        stored(pushed.clone()).await;
        p.project(&pushed, Some(&again)).await.unwrap();
        assert_eq!(
            waits().await,
            [broken, (WaitKind::ReadyToMerge, t2, None, None)]
        );
    }
);

// ---------------------------------------------------------------- unlinked-PR triage

impl Fx {
    /// A projector that opens and closes triage tasks.
    fn triager(&self) -> Projector {
        let tasks = TaskService::new(
            self.store.clone(),
            self.clock.clone(),
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        );
        self.projector().with_tasks(Arc::new(tasks))
    }

    async fn triage_on(&self) {
        axle::service::settings::set(
            &*self.store,
            self.clock.now(),
            axle::settings::SettingScope::Project(self.project.id),
            "delivery.triage_unlinked_prs",
            &serde_json::json!(true),
        )
        .await
        .unwrap();
    }

    /// The project's triage tasks: (title, status), oldest first.
    async fn triage_tasks(&self) -> Vec<(String, TaskStatus)> {
        self.store
            .list_tasks(&axle::store::TaskFilter {
                project: Some(self.project.id),
                title: Some("Triage PR #".into()),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_iter()
            .map(|t| (t.title, t.status))
            .collect()
    }
}

fn live(tasks: &[(String, TaskStatus)]) -> Vec<&str> {
    tasks
        .iter()
        .filter(|(_, s)| !matches!(s, TaskStatus::Done | TaskStatus::Cancelled))
        .map(|(t, _)| t.as_str())
        .collect()
}

store_matrix!(triage_opens_one_task_per_unlinked_pr, |store| async move {
    let f = fx(store).await;
    let p = f.triager();
    let pulls = [
        recent(40, "feat/x", "Add thing", true),
        recent(9, "feat/linked", "Linked", true),
    ];
    // Off by default: nothing.
    p.link_recent(&repo(), &pulls).await.unwrap();
    assert!(f.triage_tasks().await.is_empty());
    // On: two passes open one task for #40, none for the linked #9.
    f.triage_on().await;
    p.link_recent(&repo(), &pulls).await.unwrap();
    p.link_recent(&repo(), &pulls).await.unwrap();
    let all = f.triage_tasks().await;
    assert_eq!(live(&all), ["Triage PR #40: Add thing"], "{all:?}");
    // At most three open per project; the rest wait.
    let more: Vec<_> = (41..46)
        .map(|n| recent(n, &format!("feat/{n}"), "More", true))
        .collect();
    p.link_recent(&repo(), &more).await.unwrap();
    assert_eq!(live(&f.triage_tasks().await).len(), 3);
    // A slot frees when a triage task is done: the next pass fills it.
    let t40 = f
        .store
        .list_tasks(&axle::store::TaskFilter {
            project: Some(f.project.id),
            title: Some("Triage PR #40".into()),
            ..Default::default()
        })
        .await
        .unwrap()
        .remove(0);
    f.tasks.cancel(Caller::Human, t40.id).await.unwrap();
    p.link_recent(&repo(), &more).await.unwrap();
    assert_eq!(live(&f.triage_tasks().await).len(), 3);
    // #40 is triaged once, ever: no second task after its first one ended.
    p.link_recent(&repo(), &pulls).await.unwrap();
    let all = f.triage_tasks().await;
    assert_eq!(
        all.iter()
            .filter(|(t, _)| t.starts_with("Triage PR #40"))
            .count(),
        1
    );
});

store_matrix!(triage_closes_when_pr_linked, |store| async move {
    let f = fx(store).await;
    f.triage_on().await;
    let p = f.triager();
    let mut draft = recent(50, "feat/draft", "Draft", true);
    draft.draft = true;
    let mut bot = recent(51, "dependabot/cargo/x", "Bump x", true);
    bot.author_bot = true;
    let pulls = vec![
        draft,
        bot,
        recent(52, "release-plz-2026-12-31", "chore: release", true),
        recent(53, "feat/real", "Real work", true),
    ];
    p.link_recent(&repo(), &pulls).await.unwrap();
    let all = f.triage_tasks().await;
    assert_eq!(live(&all), ["Triage PR #53: Real work"], "{all:?}");
    // Renamed and moved under a parent, it is still tracked by its mark.
    let triage = f
        .store
        .list_tasks(&axle::store::TaskFilter {
            project: Some(f.project.id),
            title: Some("Triage PR #53".into()),
            ..Default::default()
        })
        .await
        .unwrap()
        .remove(0);
    // An agent claims it, renames it and moves it under a parent.
    f.tasks.claim(&f.owner, triage.id).await.unwrap();
    f.tasks
        .edit(
            &f.owner,
            triage.id,
            Some("Who owns the real work?".into()),
            None,
        )
        .await
        .unwrap();
    let parent = f.unlinked_task("parent").await;
    f.tasks
        .move_under(Caller::Human, triage.id, parent)
        .await
        .unwrap();
    // Still counted toward the cap: three more PRs open only two tasks.
    let more: Vec<_> = (60..63)
        .map(|n| recent(n, &format!("feat/{n}"), "More", true))
        .collect();
    p.link_recent(&repo(), &more).await.unwrap();
    assert_eq!(live(&f.triage_tasks().await).len(), 2);
    // The PR is linked after its triage task opened: the next pass cancels it.
    let t = f.unlinked_task("owner of 53").await;
    f.delivery
        .link_pr(Caller::Human, t, "https://github.com/acme/web/pull/53")
        .await
        .unwrap();
    p.link_recent(&repo(), &pulls).await.unwrap();
    let t53 = f.store.get_task(triage.id).await.unwrap().unwrap();
    assert_eq!(t53.status, TaskStatus::Cancelled);
    // A closed PR's triage task is cancelled too.
    p.link_recent(&repo(), &[recent(60, "feat/60", "More", false)])
        .await
        .unwrap();
    assert_eq!(live(&f.triage_tasks().await), ["Triage PR #61: More"]);
});

store_matrix!(triage_adopts_an_unrecorded_task, |store| async move {
    let f = fx(store).await;
    f.triage_on().await;
    // An earlier attempt claimed #40 and created its task, but never recorded it.
    let key = repo().key(40);
    f.store
        .put_engine_mark(&axle::store::EngineMarkWrite {
            key: &key,
            head_sha: "open",
            rule: "pr_triage",
            detail: &serde_json::json!({}),
            now: f.clock.now(),
        })
        .await
        .unwrap();
    let orphan = f
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: f.project.id,
                title: "Triage PR #40: Add thing".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    let pulls = [recent(40, "feat/x", "Add thing", true)];
    // A fresh claim: nobody retries yet.
    f.triager().link_recent(&repo(), &pulls).await.unwrap();
    assert_eq!(f.triage_tasks().await.len(), 1);
    // A stale one: the retry adopts the orphan instead of opening a second task, even
    // though it was cancelled meanwhile (the cancel stands).
    f.tasks.cancel(Caller::Human, orphan.id).await.unwrap();
    f.clock.advance(Duration::minutes(6));
    f.triager().link_recent(&repo(), &pulls).await.unwrap();
    let all = f.triage_tasks().await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].1, TaskStatus::Cancelled);
    let marks = f.store.engine_marks(&key).await.unwrap();
    assert!(
        marks
            .iter()
            .any(|m| m.detail["task"] == serde_json::json!(orphan.id.to_string())),
        "{marks:?}"
    );
});

store_matrix!(
    triage_sees_a_close_outside_the_recent_list,
    |store| async move {
        let f = fx(store).await;
        f.triage_on().await;
        let forge = Arc::new(ScriptedForge::default());
        let p = f.triager().with_forge(forge.clone());
        p.link_recent(&repo(), &[recent(70, "feat/old", "Old", true)])
            .await
            .unwrap();
        assert_eq!(live(&f.triage_tasks().await), ["Triage PR #70: Old"]);
        // Still open on GitHub, out of the recent list: kept.
        *forge.ones.lock().unwrap() = vec![snap(70, "aaaa")];
        p.link_recent(&repo(), &[]).await.unwrap();
        assert_eq!(live(&f.triage_tasks().await).len(), 1);
        // Closed while out of the recent list: the read sees it.
        let mut closed = snap(70, "aaaa");
        closed.change.state = CrState::Closed;
        *forge.ones.lock().unwrap() = vec![closed];
        p.link_recent(&repo(), &[]).await.unwrap();
        assert!(live(&f.triage_tasks().await).is_empty());
    }
);
