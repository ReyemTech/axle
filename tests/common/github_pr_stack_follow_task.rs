//! Stacked PR discovery and lifecycle feedback through the GitHub poller.

use std::sync::Arc;

use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::delivery::github::client::GithubClient;
use axle::delivery::github::credentials::{PurposeTokens, SecretToken};
use axle::delivery::github::poller::{Poller, PollerHandle};
use axle::domain::{
    DeliveryStage, PrState, Project, SessionId, Task, TaskEventKind, WakeKind, WakeOutcome,
    WakeTrigger,
};
use axle::http::AppState;
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::tasks::{Caller, NewTask};
use axle::settings::SettingScope;
use axle::store::{AttemptQuery, Store};
use common::github_stub::{GithubStub, StubResponse};
use serde_json::{Value, json};
use time::macros::datetime;

const T0: time::OffsetDateTime = datetime!(2026-12-02 10:00 UTC);
const REPO: &str = "github.com/acme/web";
const LIST: &str = "/repos/acme/web/pulls?state=all&sort=updated&direction=desc&per_page=50";

fn pull(number: i64, head: &str, sha: &str, base: &str) -> Value {
    json!({
        "number": number,
        "state": "open",
        "title": format!("Change {number}"),
        "html_url": format!("https://github.com/acme/web/pull/{number}"),
        "merged_at": null,
        "merge_commit_sha": null,
        "head": { "ref": head, "sha": sha },
        "base": { "ref": base, "repo": { "default_branch": "main" } },
        "mergeable": true,
        "mergeable_state": "clean",
        "user": { "login": "mario" }
    })
}

fn merged_pull(number: i64, head: &str, sha: &str) -> Value {
    let mut merged = pull(number, head, sha, "main");
    merged["state"] = json!("closed");
    merged["merged_at"] = json!("2026-12-02T09:55:00Z");
    merged["merge_commit_sha"] = json!("deaf123");
    merged
}

fn conflicting(mut pull: Value) -> Value {
    pull["mergeable_state"] = json!("dirty");
    pull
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
    fx_with_merge(true).await
}

async fn fx_with_merge(merge_token: bool) -> Fx {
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
            merge: merge_token.then(|| SecretToken::new("write-token".into())),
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
            vec![DeliveryStage::InPr, DeliveryStage::Merged],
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
    fn advance_poll_interval(&self) {
        self.clock.advance(time::Duration::seconds(120));
        self.state
            .poller
            .as_ref()
            .unwrap()
            .nudge(axle::delivery::links::RepoRef::parse("acme/web").unwrap());
    }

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

    fn list(&self, prs: Vec<Value>) {
        self.stub.get(LIST, vec![StubResponse::ok(json!(prs))]);
    }

    fn reads(&self, prs: Vec<Value>) {
        for pr in prs {
            let number = pr["number"].as_i64().unwrap();
            self.stub.get(
                &format!("/repos/acme/web/pulls/{number}"),
                vec![StubResponse::ok(pr)],
            );
        }
    }

    fn quiet(&self, prs: &[(i64, &str)]) {
        for (number, sha) in prs {
            self.stub.get(
                &format!("/repos/acme/web/commits/{sha}/check-runs?per_page=100"),
                vec![StubResponse::ok(json!({"check_runs": []}))],
            );
            self.stub.get(
                &format!("/repos/acme/web/commits/{sha}/status?per_page=100"),
                vec![StubResponse::ok(json!({"state": "pending", "statuses": []}))],
            );
            self.stub.get(
                &format!("/repos/acme/web/pulls/{number}/reviews?per_page=100"),
                vec![StubResponse::ok(json!([]))],
            );
            self.stub.get(
                &format!("/repos/acme/web/pulls/{number}/comments?sort=created&direction=desc&per_page=100"),
                vec![StubResponse::ok(json!([]))],
            );
            self.stub.get(
                &format!("/repos/acme/web/issues/{number}/comments?per_page=100"),
                vec![StubResponse::ok(json!([]))],
            );
        }
    }

    async fn restack_wakes(&self, task: axle::domain::TaskId) -> usize {
        let mut count = 0;
        for outcome in [
            WakeOutcome::Sent,
            WakeOutcome::Delivered,
            WakeOutcome::Claimed,
            WakeOutcome::Expired,
            WakeOutcome::Failed,
            WakeOutcome::Held,
            WakeOutcome::Refused,
            WakeOutcome::Skipped,
            WakeOutcome::Deferred,
        ] {
            count += self
                .store
                .wake_attempts(
                    &AttemptQuery {
                        kind: WakeKind::Wake,
                        outcome,
                        session: None,
                        task: Some(task),
                        from_agent: None,
                        triggers: Some(vec![WakeTrigger::Restack]),
                        since: T0,
                        per_prompt: true,
                    },
                    10,
                )
                .await
                .unwrap()
                .len();
        }
        count
    }
}

#[tokio::test]
async fn cross_task_base_records_parent_and_base_change_clears_it() {
    let f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    f.list(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);

    f.poller.cycle().await;

    let pr = f.store.task_prs(&[child.id]).await.unwrap().remove(0);
    assert_eq!(pr.stacked_on, Some((parent.id, 101)));

    f.advance_poll_interval();
    f.list(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", "main"),
    ]);
    f.reads(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", "main"),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;

    let pr = f.store.task_prs(&[child.id]).await.unwrap().remove(0);
    assert_eq!(pr.stacked_on, None, "paths: {:?}", f.stub.paths());
    assert_eq!(pr.state, PrState::Open);
}

#[tokio::test]
async fn stacked_child_conflict_gets_restack_instructions() {
    let f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    f.list(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        conflicting(pull(102, &child_ref, "bb2222", &parent_ref)),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.stub.get(
        "/repos/acme/web/pulls/102",
        vec![StubResponse::ok(conflicting(pull(
            102,
            &child_ref,
            "bb2222",
            &parent_ref,
        )))],
    );

    f.poller.cycle().await;
    f.advance_poll_interval();
    f.list(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;

    let notes = f.store.task_thread(child.id).await.unwrap();
    let note = notes.iter().find(|m| m.subject.as_deref().is_some_and(|s| s.contains("conflicts")));
    let note = note.unwrap_or_else(|| panic!("a stacked conflict note; paths: {:?}", f.stub.paths()));
    assert!(note.body.contains("gh stack rebase"), "{}", note.body);
    assert!(note.body.contains("git rebase --onto"), "{}", note.body);
    assert!(note.body.contains("parent PR is still open"), "{}", note.body);
}

#[tokio::test]
async fn parent_force_push_sends_one_restack_note_to_the_top_task() {
    let f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    f.list(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;

    f.advance_poll_interval();
    f.list(vec![
        pull(101, &parent_ref, "cc3333", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        pull(101, &parent_ref, "cc3333", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "cc3333"), (102, "bb2222")]);
    f.stub.get(
        "/repos/acme/web/compare/aa1111...cc3333",
        vec![StubResponse::ok(json!({
            "status": "diverged",
            "ahead_by": 1,
            "behind_by": 2
        }))],
    );
    f.poller.cycle().await;

    let events = f.store.task_events(child.id).await.unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == TaskEventKind::Restack)
            .count(),
        1,
        "paths: {:?}",
        f.stub.paths()
    );
    assert_eq!(f.restack_wakes(child.id).await, 1);
    let notes = f.store.task_thread(child.id).await.unwrap();
    let note = notes
        .iter()
        .find(|message| message.subject.as_deref().is_some_and(|s| s.contains("Restack")))
        .expect("one restack note on the top child's task");
    assert!(note.body.contains("aa1111"), "{}", note.body);
    assert!(note.body.contains("cc3333"), "{}", note.body);

    f.advance_poll_interval();
    f.list(vec![
        pull(101, &parent_ref, "cc3333", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        pull(101, &parent_ref, "cc3333", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "cc3333"), (102, "bb2222")]);
    f.poller.cycle().await;
    let events = f.store.task_events(child.id).await.unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == TaskEventKind::Restack)
            .count(),
        1
    );
    assert_eq!(f.restack_wakes(child.id).await, 1);
}

#[tokio::test]
async fn merged_parent_retargets_open_child_with_write_token() {
    let f = fx().await;
    assert!(
        axle::service::settings::effective(&*f.store, Some(f.project.id))
            .await
            .unwrap()
            .retarget_stacked()
    );
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    f.list(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;

    f.advance_poll_interval();
    f.list(vec![
        merged_pull(101, &parent_ref, "aa1111"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        merged_pull(101, &parent_ref, "aa1111"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.stub.on(
        "PATCH",
        "/repos/acme/web/pulls/102",
        vec![StubResponse::ok(json!({"base": "main"}))],
    );
    f.stub.get(
        "/repos/acme/web/pulls/102",
        vec![StubResponse::ok(pull(102, &child_ref, "bb2222", &parent_ref))],
    );
    f.stub.get(
        "/repos/acme/web/commits/deaf123",
        vec![StubResponse::ok(json!({"parents": [{"sha": "aa"}, {"sha": "bb"}]}))],
    );
    f.poller.cycle().await;

    let patches: Vec<_> = f
        .stub
        .requests()
        .into_iter()
        .filter(|request| request.method == "PATCH")
        .collect();
    assert_eq!(patches.len(), 1, "{patches:?}; paths: {:?}", f.stub.paths());
    assert_eq!(patches[0].path_and_query, "/repos/acme/web/pulls/102");
    assert_eq!(
        serde_json::from_str::<Value>(&patches[0].body).unwrap()["base"],
        "main"
    );
    assert_eq!(patches[0].authorization.as_deref(), Some("Bearer write-token"));
    assert!(f.store.task_prs(&[child.id]).await.unwrap()[0].stacked_on.is_none());
    let notes = f.store.task_thread(child.id).await.unwrap();
    assert!(
        notes
            .iter()
            .any(|message| message.body.contains("no rebase is needed")),
        "{notes:?}"
    );
}

#[tokio::test]
async fn merged_parent_without_write_token_gets_manual_retarget_command() {
    let f = fx_with_merge(false).await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    f.list(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;

    f.advance_poll_interval();
    f.list(vec![
        merged_pull(101, &parent_ref, "aa1111"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        merged_pull(101, &parent_ref, "aa1111"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.stub.get(
        "/repos/acme/web/pulls/102",
        vec![StubResponse::ok(pull(102, &child_ref, "bb2222", &parent_ref))],
    );
    f.stub.get(
        "/repos/acme/web/commits/deaf123",
        vec![StubResponse::ok(json!({"parents": [{"sha": "aa"}]}))],
    );
    f.poller.cycle().await;

    assert!(!f
        .stub
        .requests()
        .iter()
        .any(|request| request.method == "PATCH"));
    let notes = f.store.task_thread(child.id).await.unwrap();
    assert!(
        notes
            .iter()
            .any(|message| {
                message.body.contains("gh pr edit 102 --base main")
                    && message.body.contains("Restack onto `origin/main`")
            }),
        "{notes:?}"
    );
}

#[tokio::test]
async fn retarget_setting_off_gets_manual_command_even_with_write_token() {
    let f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    axle::service::settings::set(
        &*f.store,
        T0,
        SettingScope::Project(f.project.id),
        "delivery.retarget_stacked",
        &json!(false),
    )
    .await
    .unwrap();
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    f.list(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;

    f.advance_poll_interval();
    f.list(vec![
        merged_pull(101, &parent_ref, "aa1111"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        merged_pull(101, &parent_ref, "aa1111"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.stub.get(
        "/repos/acme/web/pulls/102",
        vec![StubResponse::ok(pull(102, &child_ref, "bb2222", &parent_ref))],
    );
    f.poller.cycle().await;

    assert!(!f
        .stub
        .requests()
        .iter()
        .any(|request| request.method == "PATCH"));
    let notes = f.store.task_thread(child.id).await.unwrap();
    assert!(
        notes
            .iter()
            .any(|message| message.body.contains("gh pr edit 102 --base main")),
        "{notes:?}"
    );
}
