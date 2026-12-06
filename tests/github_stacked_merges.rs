//! Stacked PRs of different tasks merged into their parent's branch, against the scripted
//! GitHub stub: the child keeps its stack record and waits at In PR ("follows #N"), moves to
//! Merged with the commit that reached the default branch once its parent (or the root of a
//! longer chain) merges there, and becomes a closed stall when a parent closes unmerged.

#[allow(unused_macros)]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::delivery::github::client::GithubClient;
use axle::delivery::github::credentials::{PurposeTokens, SecretToken};
use axle::delivery::github::poller::{Poller, PollerHandle};
use axle::domain::{DeliveryStage, PrState, Project, SessionId, Task, TaskId, TaskPr};
use axle::http::AppState;
use axle::service::delivery::github::{Stall, follows_note, stall};
use axle::service::delivery::landing::lineage;
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::tasks::{Caller, NewTask};
use axle::store::Store;
use common::github_stub::{GithubStub, StubResponse};
use serde_json::{Value, json};
use time::macros::datetime;

const T0: time::OffsetDateTime = datetime!(2026-12-02 10:00 UTC);
const REPO: &str = "github.com/acme/web";
const LIST: &str = "/repos/acme/web/pulls?state=all&sort=updated&direction=desc&per_page=50";

fn pull(number: i64, head: &str, base: &str) -> Value {
    json!({
        "number": number,
        "state": "open",
        "title": format!("Change {number}"),
        "html_url": format!("https://github.com/acme/web/pull/{number}"),
        "merged_at": null,
        "merge_commit_sha": null,
        "head": { "ref": head, "sha": format!("{number}aa") },
        "base": { "ref": base, "repo": { "default_branch": "main" } },
        "mergeable": true,
        "mergeable_state": "clean",
        "user": { "login": "mario" }
    })
}

/// `pull`, merged at `10:mm` with merge commit `m{number}`.
fn merged(number: i64, head: &str, base: &str, minute: u32) -> Value {
    let mut p = pull(number, head, base);
    p["state"] = json!("closed");
    p["merged_at"] = json!(format!("2026-12-02T10:{minute:02}:00Z"));
    p["merge_commit_sha"] = json!(format!("m{number}"));
    p
}

fn closed(number: i64, head: &str, base: &str) -> Value {
    let mut p = pull(number, head, base);
    p["state"] = json!("closed");
    p
}

struct Fx {
    stub: GithubStub,
    store: Arc<dyn Store>,
    _db: common::TempDb,
    clock: Arc<TestClock>,
    state: AppState,
    poller: Poller,
    owner: axle::service::identity::Resolved,
    project: Project,
}

async fn fx() -> Fx {
    let stub = GithubStub::start().await;
    let (store, db) = common::sqlite_store().await;
    let clock = Arc::new(TestClock::new(T0));
    let config = ServerConfig::from_lookup(|key| match key {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        "AXL_GITHUB_TOKEN" => Some("token".into()),
        "AXL_GITHUB_API_URL" => Some(stub.url.clone()),
        _ => None,
    })
    .unwrap();
    let mut state = AppState::new(store.clone(), clock.clone(), config);
    state.poller = Some(PollerHandle::new());
    let client = GithubClient::new(
        stub.url.clone(),
        Arc::new(PurposeTokens {
            read: Some(SecretToken::new("read-token".into())),
            merge: None,
        }),
        store.clone(),
        clock.clone(),
    );
    let poller = Poller::new(&state, client, Arc::new(|_| {}));
    let (token, _) = state.auth.create("test").await.unwrap();
    let owner = IdentityService::resolve(
        &*store,
        &TestClock::new(T0),
        IdentityInput {
            project_key: Some(REPO.into()),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token,
            folder: None,
        },
    )
    .await
    .unwrap();
    let project = owner.project.clone().unwrap();
    state
        .delivery
        .set_stages(
            &project,
            vec![
                DeliveryStage::InPr,
                DeliveryStage::Merged,
                DeliveryStage::Released,
            ],
        )
        .await
        .unwrap();
    Fx {
        stub,
        store,
        _db: db,
        clock,
        state,
        poller,
        owner,
        project,
    }
}

impl Fx {
    async fn claimed(&self, title: &str, number: i64) -> Task {
        let task = self
            .state
            .tasks
            .create(
                Caller::Agent(&self.owner),
                NewTask {
                    project_id: self.project.id,
                    title: title.into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        self.state.tasks.claim(&self.owner, task.id).await.unwrap();
        self.state
            .delivery
            .link_pr(
                Caller::Agent(&self.owner),
                task.id,
                &format!("https://github.com/acme/web/pull/{number}"),
            )
            .await
            .unwrap()
    }

    /// GitHub's view for one cycle: the list and each PR, quiet CI and reviews; then a cycle.
    async fn cycle(&self, prs: &[Value]) {
        self.stub.get(LIST, vec![StubResponse::ok(json!(prs))]);
        for pr in prs {
            let number = pr["number"].as_i64().unwrap();
            let sha = pr["head"]["sha"].as_str().unwrap();
            self.stub.get(
                &format!("/repos/acme/web/pulls/{number}"),
                vec![StubResponse::ok(pr.clone())],
            );
            self.stub.get(
                &format!("/repos/acme/web/commits/{sha}/check-runs?per_page=100"),
                vec![StubResponse::ok(json!({"check_runs": []}))],
            );
            self.stub.get(
                &format!("/repos/acme/web/commits/{sha}/status?per_page=100"),
                vec![StubResponse::ok(
                    json!({"state": "pending", "statuses": []}),
                )],
            );
            for path in [
                format!("/repos/acme/web/pulls/{number}/reviews?per_page=100"),
                format!(
                    "/repos/acme/web/pulls/{number}/comments?sort=created&direction=desc&per_page=100"
                ),
                format!("/repos/acme/web/issues/{number}/comments?per_page=100"),
                format!("/repos/acme/web/pulls/{number}/files?per_page=100"),
            ] {
                self.stub.get(&path, vec![StubResponse::ok(json!([]))]);
            }
        }
        self.poller.cycle().await;
        self.clock.advance(time::Duration::seconds(120));
        self.state
            .poller
            .as_ref()
            .unwrap()
            .nudge(axle::delivery::links::RepoRef::parse("acme/web").unwrap());
    }

    async fn task(&self, id: TaskId) -> Task {
        self.store.get_task(id).await.unwrap().unwrap()
    }

    async fn pr(&self, id: TaskId) -> TaskPr {
        self.store.task_pr(id).await.unwrap().unwrap()
    }

    /// The merge commit the task's Merged stage recorded.
    async fn merged_sha(&self, id: TaskId) -> Option<String> {
        self.store
            .task_stages(id)
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.stage == DeliveryStage::Merged)
            .and_then(|r| r.detail)
            .and_then(|d| d["sha"].as_str().map(str::to_string))
    }

    /// `stall` and `follows_note` of the task's current PR, as the UI reads them.
    async fn stall_and_note(&self, id: TaskId) -> (Option<Stall>, Option<String>) {
        let task = self.task(id).await;
        let pr = self.pr(id).await;
        let known = lineage(&*self.store, std::slice::from_ref(&pr))
            .await
            .unwrap();
        (
            stall(&pr, task.delivery_stage, &known),
            follows_note(&pr, task.delivery_stage, &known),
        )
    }
}

#[tokio::test]
async fn stacked_child_follows_its_parent_to_merged() {
    let f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    f.cycle(&[pull(101, "feat/p", "main"), pull(102, "feat/c", "feat/p")])
        .await;
    assert_eq!(f.pr(child.id).await.stacked_on, Some((parent.id, 101)));

    // The child merges into its parent's branch: it keeps its stack record, stays at In PR
    // and is no stall.
    f.cycle(&[
        pull(101, "feat/p", "main"),
        merged(102, "feat/c", "feat/p", 5),
    ])
    .await;
    let pr = f.pr(child.id).await;
    assert_eq!(pr.state, PrState::Merged);
    assert_eq!(pr.stacked_on, Some((parent.id, 101)));
    assert_eq!(pr.default_branch.as_deref(), Some("main"));
    assert_eq!(
        f.task(child.id).await.delivery_stage,
        Some(DeliveryStage::InPr)
    );
    assert_eq!(
        f.stall_and_note(child.id).await,
        (
            None,
            Some("Merged into #101's branch; follows #101".to_string())
        )
    );

    // The parent merges into main: the child follows it to Merged, with its merge commit.
    f.cycle(&[
        merged(101, "feat/p", "main", 10),
        merged(102, "feat/c", "feat/p", 5),
    ])
    .await;
    assert_eq!(
        f.task(parent.id).await.delivery_stage,
        Some(DeliveryStage::Merged)
    );
    assert_eq!(
        f.task(child.id).await.delivery_stage,
        Some(DeliveryStage::Merged)
    );
    assert_eq!(f.merged_sha(child.id).await.as_deref(), Some("m101"));
    assert_eq!(f.stall_and_note(child.id).await, (None, None));
}

#[tokio::test]
async fn a_chain_of_three_follows_its_root() {
    let f = fx().await;
    let root = f.claimed("Root", 101).await;
    let mid = f.claimed("Middle", 102).await;
    let leaf = f.claimed("Leaf", 103).await;
    f.cycle(&[
        pull(101, "feat/a", "main"),
        pull(102, "feat/b", "feat/a"),
        pull(103, "feat/c", "feat/b"),
    ])
    .await;
    f.cycle(&[
        pull(101, "feat/a", "main"),
        merged(102, "feat/b", "feat/a", 6),
        merged(103, "feat/c", "feat/b", 4),
    ])
    .await;
    for t in [mid.id, leaf.id] {
        assert_eq!(f.task(t).await.delivery_stage, Some(DeliveryStage::InPr));
        assert_eq!(f.stall_and_note(t).await.0, None);
    }
    assert_eq!(
        f.stall_and_note(leaf.id).await.1.as_deref(),
        Some("Merged into #102's branch; follows #102 (waiting for #101)")
    );
    f.cycle(&[
        merged(101, "feat/a", "main", 9),
        merged(102, "feat/b", "feat/a", 6),
        merged(103, "feat/c", "feat/b", 4),
    ])
    .await;
    for t in [root.id, mid.id, leaf.id] {
        assert_eq!(f.task(t).await.delivery_stage, Some(DeliveryStage::Merged));
        assert_eq!(f.merged_sha(t).await.as_deref(), Some("m101"));
    }
}

#[tokio::test]
async fn a_parent_closed_unmerged_stalls_the_child() {
    let f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    f.cycle(&[pull(101, "feat/p", "main"), pull(102, "feat/c", "feat/p")])
        .await;
    f.cycle(&[
        pull(101, "feat/p", "main"),
        merged(102, "feat/c", "feat/p", 5),
    ])
    .await;
    f.cycle(&[
        closed(101, "feat/p", "main"),
        merged(102, "feat/c", "feat/p", 5),
    ])
    .await;
    assert_eq!(f.pr(parent.id).await.state, PrState::Closed);
    assert_eq!(
        f.task(child.id).await.delivery_stage,
        Some(DeliveryStage::InPr)
    );
    assert_eq!(
        f.stall_and_note(child.id).await,
        (
            Some(Stall::ParentClosed {
                parent: 101,
                closed: 101
            }),
            None
        )
    );
}

#[tokio::test]
async fn merged_into_an_unrelated_branch_stays_merged_elsewhere() {
    let f = fx().await;
    let t = f.claimed("Release fix", 101).await;
    let _other = f.claimed("Other", 102).await;
    f.cycle(&[
        pull(101, "fix/x", "release/1.4"),
        pull(102, "feat/y", "main"),
    ])
    .await;
    f.cycle(&[
        merged(101, "fix/x", "release/1.4", 5),
        pull(102, "feat/y", "main"),
    ])
    .await;
    assert_eq!(f.task(t.id).await.delivery_stage, Some(DeliveryStage::InPr));
    assert_eq!(
        f.stall_and_note(t.id).await,
        (Some(Stall::MergedInto("release/1.4".into())), None)
    );
}

/// A follower whose Merged stage was written but whose completion failed is completed when
/// its parent's merge is applied again.
#[tokio::test]
async fn a_follower_whose_completion_failed_is_completed_on_the_next_read() {
    let mut f = fx().await;
    f.state
        .delivery
        .set_stages(&f.project, vec![DeliveryStage::InPr, DeliveryStage::Merged])
        .await
        .unwrap();
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    // The parent's agent completed it; the child's is still claimed.
    f.state
        .tasks
        .complete(
            &f.owner,
            parent.id,
            axle::service::tasks::Completion {
                summary: "shipped".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    f.cycle(&[pull(101, "feat/p", "main"), pull(102, "feat/c", "feat/p")])
        .await;
    f.cycle(&[
        pull(101, "feat/p", "main"),
        merged(102, "feat/c", "feat/p", 5),
    ])
    .await;
    assert_eq!(
        f.task(child.id).await.delivery_stage,
        Some(DeliveryStage::InPr)
    );
    let claimed = f.task(child.id).await.status;
    assert!(
        matches!(
            claimed,
            axle::domain::TaskStatus::Claimed | axle::domain::TaskStatus::Blocked
        ),
        "{claimed:?}"
    );

    // The parent's merge is applied while completing the child fails once.
    let pausing = common::pausing_store::PausingStore::new(f.store.clone());
    pausing.fail_once("complete_task");
    let store: Arc<dyn Store> = pausing;
    f.state.delivery = Arc::new(
        axle::service::delivery::DeliveryService::new(store, f.clock.clone())
            .with_events(f.state.bus.clone()),
    );
    let repo = axle::delivery::links::RepoRef::parse("acme/web").unwrap();
    let pull: axle::delivery::github::api::PullRequest =
        serde_json::from_value(merged(101, "feat/p", "main", 10)).unwrap();
    assert!(f.state.delivery.apply_pr(&repo, &pull, true).await.is_err());
    let now = f.task(child.id).await;
    assert_eq!(now.delivery_stage, Some(DeliveryStage::Merged));
    assert_eq!(now.status, claimed);

    // Read again: the child is completed, not skipped for being at Merged already.
    f.state.delivery.apply_pr(&repo, &pull, true).await.unwrap();
    assert_eq!(
        f.task(child.id).await.status,
        axle::domain::TaskStatus::Done
    );
}

/// A task with one PR merged into main and another merged into a stack whose parent then
/// closed unmerged does not reach Merged: its later work never landed.
#[tokio::test]
async fn a_direct_merge_does_not_hide_a_closed_stack() {
    let f = fx().await;
    let _parent = f.claimed("Parent", 101).await;
    let t = f.claimed("Two PRs", 110).await;
    f.state
        .delivery
        .link_pr(
            Caller::Agent(&f.owner),
            t.id,
            "https://github.com/acme/web/pull/111",
        )
        .await
        .unwrap();
    f.cycle(&[
        pull(101, "feat/p", "main"),
        pull(110, "feat/t1", "main"),
        pull(111, "feat/t2", "feat/p"),
    ])
    .await;
    f.cycle(&[
        pull(101, "feat/p", "main"),
        pull(110, "feat/t1", "main"),
        merged(111, "feat/t2", "feat/p", 3),
    ])
    .await;
    f.cycle(&[
        closed(101, "feat/p", "main"),
        merged(110, "feat/t1", "main", 8),
        merged(111, "feat/t2", "feat/p", 3),
    ])
    .await;
    assert_eq!(f.task(t.id).await.delivery_stage, Some(DeliveryStage::InPr));
}

/// A task with one PR merged into another task's parent (B, 10:03) and one merged straight
/// into main (A, 10:05) records the parent's landing (10:09) as its delivery, not A.
#[tokio::test]
async fn the_latest_landing_is_the_delivery_merge() {
    let f = fx().await;
    let _parent = f.claimed("Parent", 101).await;
    let t = f.claimed("Two PRs", 110).await;
    f.state
        .delivery
        .link_pr(
            Caller::Agent(&f.owner),
            t.id,
            "https://github.com/acme/web/pull/111",
        )
        .await
        .unwrap();
    f.cycle(&[
        pull(101, "feat/p", "main"),
        pull(110, "feat/a", "main"),
        pull(111, "feat/b", "feat/p"),
    ])
    .await;
    f.cycle(&[
        pull(101, "feat/p", "main"),
        pull(110, "feat/a", "main"),
        merged(111, "feat/b", "feat/p", 3),
    ])
    .await;
    f.cycle(&[
        pull(101, "feat/p", "main"),
        merged(110, "feat/a", "main", 5),
        merged(111, "feat/b", "feat/p", 3),
    ])
    .await;
    // B still follows its open parent: the task waits.
    assert_eq!(f.task(t.id).await.delivery_stage, Some(DeliveryStage::InPr));
    f.cycle(&[
        merged(101, "feat/p", "main", 9),
        merged(110, "feat/a", "main", 5),
        merged(111, "feat/b", "feat/p", 3),
    ])
    .await;
    assert_eq!(
        f.task(t.id).await.delivery_stage,
        Some(DeliveryStage::Merged)
    );
    assert_eq!(f.merged_sha(t.id).await.as_deref(), Some("m101"));
}

const CHILD_READ: &str = "/repos/acme/web/pulls/102";

impl Fx {
    /// Whether the last cycle read PR #102 on its own.
    fn read_child(&self) -> bool {
        self.stub.paths().iter().any(|p| p == CHILD_READ)
    }
}

/// A child merged into an open parent's branch is not read again while the parent stays
/// open; the parent's merge still moves it to Merged.
#[tokio::test]
async fn a_follower_is_not_read_while_its_parent_is_open() {
    let f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    f.cycle(&[pull(101, "feat/p", "main"), pull(102, "feat/c", "feat/p")])
        .await;
    let follows = [
        pull(101, "feat/p", "main"),
        merged(102, "feat/c", "feat/p", 5),
    ];
    f.cycle(&follows).await;
    assert_eq!(f.pr(child.id).await.state, PrState::Merged);

    for _ in 0..2 {
        f.stub.clear();
        f.cycle(&follows).await;
        assert!(!f.read_child(), "{:?}", f.stub.paths());
        assert!(
            f.stub
                .paths()
                .iter()
                .any(|p| p == "/repos/acme/web/pulls/101"),
            "{:?}",
            f.stub.paths()
        );
    }
    assert_eq!(
        f.task(child.id).await.delivery_stage,
        Some(DeliveryStage::InPr)
    );

    f.cycle(&[
        merged(101, "feat/p", "main", 10),
        merged(102, "feat/c", "feat/p", 5),
    ])
    .await;
    assert_eq!(
        f.task(parent.id).await.delivery_stage,
        Some(DeliveryStage::Merged)
    );
    assert_eq!(
        f.task(child.id).await.delivery_stage,
        Some(DeliveryStage::Merged)
    );
    assert_eq!(f.merged_sha(child.id).await.as_deref(), Some("m101"));
}

/// Once the parent closes unmerged, the child is read again and still shows its stall.
#[tokio::test]
async fn a_follower_of_a_closed_parent_is_read_again() {
    let f = fx().await;
    let _parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    f.cycle(&[pull(101, "feat/p", "main"), pull(102, "feat/c", "feat/p")])
        .await;
    f.cycle(&[
        pull(101, "feat/p", "main"),
        merged(102, "feat/c", "feat/p", 5),
    ])
    .await;
    let closed_parent = [
        closed(101, "feat/p", "main"),
        merged(102, "feat/c", "feat/p", 5),
    ];
    f.cycle(&closed_parent).await;
    f.stub.clear();
    f.cycle(&closed_parent).await;
    assert!(f.read_child(), "{:?}", f.stub.paths());
    assert_eq!(
        f.task(child.id).await.delivery_stage,
        Some(DeliveryStage::InPr)
    );
    assert_eq!(
        f.stall_and_note(child.id).await.0,
        Some(Stall::ParentClosed {
            parent: 101,
            closed: 101
        })
    );
}

/// A child merged into the branch of a PR no task tracks is read every cycle, as before.
#[tokio::test]
async fn a_child_of_an_untracked_parent_is_still_read() {
    let f = fx().await;
    let _other = f.claimed("Other", 110).await;
    let child = f.claimed("Child", 102).await;
    f.cycle(&[
        pull(101, "feat/p", "main"),
        pull(102, "feat/c", "feat/p"),
        pull(110, "feat/o", "main"),
    ])
    .await;
    let prs = [
        pull(101, "feat/p", "main"),
        merged(102, "feat/c", "feat/p", 5),
        pull(110, "feat/o", "main"),
    ];
    f.cycle(&prs).await;
    assert_eq!(f.pr(child.id).await.state, PrState::Merged);
    f.stub.clear();
    f.cycle(&prs).await;
    assert!(f.read_child(), "{:?}", f.stub.paths());
    assert_eq!(
        f.task(child.id).await.delivery_stage,
        Some(DeliveryStage::InPr)
    );
}
