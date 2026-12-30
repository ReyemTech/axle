//! `work.triggers`' `ci_failed` rules (`delivery::github::event_rules`) against a fake GitHub.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::delivery::engine::webhook::WebhookHint;
use axle::delivery::github::client::GithubClient;
use axle::delivery::github::credentials::{PurposeTokens, SecretToken};
use axle::delivery::github::event_rules::{GithubEventRules, SOURCE};
use axle::delivery::links::RepoRef;
use axle::domain::{Project, SessionId, Task, TaskStatus, short_id};
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::messages::MessageService;
use axle::service::tasks::TaskService;
use axle::settings::SettingScope;
use axle::store::{Store, TaskFilter};
use common::github_stub::{GithubStub, StubResponse};
use serde_json::json;
use time::Duration;
use time::macros::datetime;

const T0: time::OffsetDateTime = datetime!(2026-12-28 12:00 UTC);

struct Fixture {
    store: Arc<dyn Store>,
    stub: GithubStub,
    rules: GithubEventRules,
    tasks: Arc<TaskService>,
    clock: Arc<TestClock>,
    messages: Arc<MessageService>,
    /// The store under `rules`, which can hold one call (`pause_at`).
    pausing: Arc<common::pausing_store::PausingStore>,
    project: Project,
    _db: common::TempDb,
}

async fn fixture() -> Fixture {
    let stub = GithubStub::start().await;
    let (store, db) = common::sqlite_store().await;
    let clock = Arc::new(TestClock::new(T0));
    let project = store
        .upsert_project("github.com/acme/web", "web", clock.now())
        .await
        .unwrap();
    axle::service::settings::set(
        &*store,
        clock.now(),
        SettingScope::Project(project.id),
        "work.triggers",
        &json!({"red": {"on": "ci_failed", "title": "main is red", "body": "Fix the build."}}),
    )
    .await
    .unwrap();
    let creds = Arc::new(PurposeTokens {
        read: Some(SecretToken::new("ghp_read".into())),
        merge: None,
    });
    let client = Arc::new(GithubClient::new(
        stub.url.clone(),
        creds,
        store.clone(),
        clock.clone(),
    ));
    let tasks = Arc::new(TaskService::new(
        store.clone(),
        clock.clone(),
        Duration::minutes(15),
        Duration::hours(2),
        Duration::seconds(90),
    ));
    let messages = Arc::new(MessageService::new(store.clone(), clock.clone()));
    let pausing = common::pausing_store::PausingStore::new(store.clone());
    let held: Arc<dyn Store> = pausing.clone();
    let rules = GithubEventRules::new(
        held.clone(),
        client,
        Arc::new(TaskService::new(
            held.clone(),
            clock.clone(),
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        )),
        Arc::new(MessageService::new(held, clock.clone())),
        clock.clone(),
    );
    Fixture {
        store,
        stub,
        rules,
        tasks,
        clock,
        messages,
        pausing,
        project,
        _db: db,
    }
}

fn repo() -> RepoRef {
    RepoRef::parse("acme/web").unwrap()
}

fn hint() -> Vec<WebhookHint> {
    vec![WebhookHint::DefaultBranchChecks("main".into())]
}

impl Fixture {
    /// An agent claims `t` (into `planning`: trigger tasks need a plan).
    async fn claim(&self, t: &Task) {
        let agent = IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some("github.com/acme/web".into()),
                host: "mac".into(),
                harness: "codex".into(),
                session: SessionId::new(),
                token: common::token(&*self.store).await,
                folder: None,
            },
        )
        .await
        .unwrap();
        self.tasks.claim(&agent, t.id).await.unwrap();
    }

    /// `main` at `sha` with one check run that ends in `conclusion`.
    fn head(&self, sha: &str, conclusion: &str) {
        self.stub.get(
            "/repos/acme/web/branches/main",
            vec![StubResponse::ok(
                json!({"name": "main", "commit": {"sha": sha}}),
            )],
        );
        self.stub.get(
            &format!("/repos/acme/web/commits/{sha}/check-runs?per_page=100&page=1"),
            vec![StubResponse::ok(json!({"total_count": 1, "check_runs": [
                {"name": "test (1/8)", "status": "completed", "conclusion": conclusion}
            ]}))],
        );
        self.stub.get(
            &format!("/repos/acme/web/commits/{sha}/check-suites?per_page=100"),
            vec![StubResponse::ok(json!({"check_suites": [
                {"status": "completed", "latest_check_runs_count": 1}
            ]}))],
        );
        self.stub.get(
            &format!("/repos/acme/web/commits/{sha}/status"),
            vec![StubResponse::ok(
                json!({"state": "pending", "statuses": [], "total_count": 0}),
            )],
        );
    }

    async fn tasks(&self) -> Vec<Task> {
        self.store
            .list_tasks(&TaskFilter {
                project: Some(self.project.id),
                ..TaskFilter::default()
            })
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn red_default_branch_opens_one_task() {
    let f = fixture().await;
    f.head("aaaa1111", "failure");
    assert_eq!(f.rules.observe(&repo(), &hint()).await.unwrap(), 1);
    let first = f.tasks().await.remove(0);
    let posts = f.messages.thread(first.id).await.unwrap().len();
    for _ in 0..20 {
        assert_eq!(f.rules.observe(&repo(), &hint()).await.unwrap(), 0);
    }
    let tasks = f.tasks().await;
    assert_eq!(tasks.len(), 1);
    let t = &tasks[0];
    assert_eq!(t.title, "main is red");
    assert!(t.body.starts_with("Fix the build.\n\n"), "{}", t.body);
    assert!(t.body.contains("red at aaaa111"), "{}", t.body);
    assert!(t.body.contains("> test (1/8)"), "{}", t.body);
    let refs = f.store.list_external_refs_for_task(t.id).await.unwrap();
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].source, SOURCE);
    assert_eq!(refs[0].host, format!("{}/red/acme/web@main", f.project.id));
    // No posts: further failures only leave the task as it is.
    assert_eq!(f.messages.thread(t.id).await.unwrap().len(), posts);
    // A hint without the default-branch hint reads nothing.
    let before = f.stub.requests().len();
    let other = vec![WebhookHint::Head("aaaa1111".into())];
    assert_eq!(f.rules.observe(&repo(), &other).await.unwrap(), 0);
    assert_eq!(f.stub.requests().len(), before);
}

#[tokio::test]
async fn green_default_branch_cancels_the_unclaimed_task() {
    let f = fixture().await;
    f.head("aaaa1111", "failure");
    f.rules.observe(&repo(), &hint()).await.unwrap();
    let first = f.tasks().await.remove(0);
    // Still running is neither red nor green.
    f.stub.get(
        "/repos/acme/web/branches/main",
        vec![StubResponse::ok(json!({"commit": {"sha": "bbbb2222"}}))],
    );
    f.stub.get(
        "/repos/acme/web/commits/bbbb2222/check-runs?per_page=100&page=1",
        vec![StubResponse::ok(json!({"check_runs": [
            {"name": "test", "status": "in_progress", "conclusion": null}
        ]}))],
    );
    f.stub.get(
        "/repos/acme/web/commits/bbbb2222/status",
        vec![StubResponse::ok(
            json!({"state": "pending", "statuses": []}),
        )],
    );
    assert_eq!(f.rules.observe(&repo(), &hint()).await.unwrap(), 0);
    f.head("cccc3333", "success");
    assert_eq!(f.rules.observe(&repo(), &hint()).await.unwrap(), 1);
    let cancelled = f.store.get_task(first.id).await.unwrap().unwrap();
    assert_eq!(cancelled.status, TaskStatus::Cancelled);
    let thread = f.messages.thread(first.id).await.unwrap();
    assert!(
        thread
            .iter()
            .any(|m| m.body.contains("green again at cccc333")),
        "{thread:?}"
    );
    // Green again changes nothing.
    assert_eq!(f.rules.observe(&repo(), &hint()).await.unwrap(), 0);
    // The next red opens a new task that names the old one.
    f.head("dddd4444", "failure");
    assert_eq!(f.rules.observe(&repo(), &hint()).await.unwrap(), 1);
    let tasks = f.tasks().await;
    assert_eq!(tasks.len(), 2);
    let second = tasks.iter().find(|t| t.id != first.id).unwrap();
    assert!(second.body.contains(&short_id(first.id)), "{}", second.body);
    let refs = f
        .store
        .list_external_refs_for_task(second.id)
        .await
        .unwrap();
    assert_eq!(refs[0].external_id, first.id.to_string());
}

#[tokio::test]
async fn green_only_notes_a_claimed_task_once() {
    let f = fixture().await;
    f.head("aaaa1111", "failure");
    f.rules.observe(&repo(), &hint()).await.unwrap();
    let t = f.tasks().await.remove(0);
    // Claimed by an agent (into `planning`: trigger tasks need a plan).
    f.claim(&t).await;
    let claimed = f.store.get_task(t.id).await.unwrap().unwrap().status;
    assert_ne!(claimed, TaskStatus::Open);
    f.head("cccc3333", "success");
    assert_eq!(f.rules.observe(&repo(), &hint()).await.unwrap(), 1);
    assert_eq!(f.rules.observe(&repo(), &hint()).await.unwrap(), 0);
    let still = f.store.get_task(t.id).await.unwrap().unwrap();
    assert_eq!(still.status, claimed);
    let notes = f
        .messages
        .thread(t.id)
        .await
        .unwrap()
        .into_iter()
        .filter(|m| m.body.contains("green again"))
        .count();
    assert_eq!(notes, 1);
}

#[tokio::test]
async fn reconcile_reads_the_default_branch_of_each_ruled_repo() {
    let f = fixture().await;
    f.stub.get(
        "/repos/acme/web",
        vec![StubResponse::ok(
            json!({"full_name": "acme/web", "default_branch": "main"}),
        )],
    );
    f.head("aaaa1111", "failure");
    assert_eq!(f.rules.reconcile().await.unwrap(), 1);
    assert_eq!(f.rules.reconcile().await.unwrap(), 0);
    assert_eq!(f.tasks().await.len(), 1);
}

#[tokio::test]
async fn a_failure_on_a_later_page_of_check_runs_is_red() {
    let f = fixture().await;
    f.head("aaaa1111", "success");
    f.stub.get(
        "/repos/acme/web/commits/aaaa1111/check-runs?per_page=100&page=1",
        vec![
            StubResponse::ok(json!({"check_runs": [
                {"name": "lint", "status": "completed", "conclusion": "success"}
            ]}))
            .header(
                "link",
                "<https://api.github.com/repos/acme/web/commits/aaaa1111/check-runs?per_page=100&page=2>; rel=\"next\"",
            ),
        ],
    );
    f.stub.get(
        "/repos/acme/web/commits/aaaa1111/check-runs?per_page=100&page=2",
        vec![StubResponse::ok(json!({"check_runs": [
            {"name": "test", "status": "completed", "conclusion": "failure"}
        ]}))],
    );
    assert_eq!(f.rules.observe(&repo(), &hint()).await.unwrap(), 1);
    assert!(f.tasks().await[0].body.contains("> test"));
}

#[tokio::test]
async fn a_suite_still_starting_keeps_the_task_open() {
    let f = fixture().await;
    f.head("aaaa1111", "failure");
    f.rules.observe(&repo(), &hint()).await.unwrap();
    let t = f.tasks().await.remove(0);
    f.head("cccc3333", "success");
    f.stub.get(
        "/repos/acme/web/commits/cccc3333/check-suites?per_page=100",
        vec![StubResponse::ok(json!({"check_suites": [
            {"status": "completed", "latest_check_runs_count": 1},
            {"status": "queued", "latest_check_runs_count": 2}
        ]}))],
    );
    assert_eq!(f.rules.observe(&repo(), &hint()).await.unwrap(), 0);
    let still = f.store.get_task(t.id).await.unwrap().unwrap();
    assert_eq!(still.status, TaskStatus::Open);
}

#[tokio::test]
async fn a_claim_between_the_read_and_the_cancel_keeps_the_task() {
    let f = fixture().await;
    f.head("aaaa1111", "failure");
    f.rules.observe(&repo(), &hint()).await.unwrap();
    let t = f.tasks().await.remove(0);
    f.head("cccc3333", "success");
    // The cancel's transition is held until an agent has claimed the task.
    let mut paused = f.pausing.pause_at("transition_task");
    let claimer = async {
        paused.reached().await;
        f.claim(&t).await;
        paused.resume();
    };
    let (r, h) = (repo(), hint());
    let (changed, ()) = tokio::join!(f.rules.observe(&r, &h), claimer);
    assert_eq!(changed.unwrap(), 1);
    let still = f.store.get_task(t.id).await.unwrap().unwrap();
    assert_ne!(still.status, TaskStatus::Cancelled);
    assert_ne!(still.status, TaskStatus::Open);
    let thread = f.messages.thread(t.id).await.unwrap();
    assert!(
        thread
            .iter()
            .any(|m| m.body.contains("Finish or cancel this task")),
        "{thread:?}"
    );
}

#[tokio::test]
async fn a_failed_status_past_the_first_page_of_contexts_is_red() {
    let f = fixture().await;
    f.head("aaaa1111", "success");
    // The rows shown all passed; the aggregate state covers the contexts on later pages.
    f.stub.get(
        "/repos/acme/web/commits/aaaa1111/status",
        vec![StubResponse::ok(
            json!({"state": "failure", "total_count": 31,
            "statuses": [{"context": "ok", "state": "success"}]}),
        )],
    );
    assert_eq!(f.rules.observe(&repo(), &hint()).await.unwrap(), 1);
    assert!(f.tasks().await[0].body.contains("> commit status"));
}

#[tokio::test]
async fn security_alert_is_re_read_filtered_and_closed_after_dismissal() {
    let f = fixture().await;
    axle::service::settings::set(
        &*f.store,
        f.clock.now(),
        SettingScope::Project(f.project.id),
        "work.triggers",
        &json!({"security": {"on": "security_alert", "title": "Review security alert", "min_severity": "high"}}),
    )
    .await
    .unwrap();
    let hint = vec![WebhookHint::Alert {
        kind: "dependabot".into(),
        number: 7,
    }];
    f.stub.get(
        "/repos/acme/web/dependabot/alerts/7",
        vec![
            StubResponse::ok(json!({"number": 7, "state": "open", "security_advisory": {
                "severity": "medium", "summary": "old data from the webhook"}})),
            StubResponse::ok(json!({"number": 7, "state": "open", "security_advisory": {
                "severity": "critical", "summary": "Unsafe dependency"}})),
            StubResponse::ok(
                json!({"number": 7, "state": "dismissed", "security_advisory": {
                "severity": "critical", "summary": "Unsafe dependency"}}),
            ),
        ],
    );
    assert_eq!(f.rules.observe(&repo(), &hint).await.unwrap(), 0);
    assert!(f.tasks().await.is_empty());
    assert_eq!(f.rules.observe(&repo(), &hint).await.unwrap(), 1);
    let task = f.tasks().await.remove(0);
    assert_eq!(task.title, "Review security alert");
    let refs = f.store.list_external_refs_for_task(task.id).await.unwrap();
    assert_eq!(
        refs[0].host,
        format!("{}/security/acme/web/dependabot/7", f.project.id)
    );
    assert!(task.requires_plan);
    assert!(task.body.contains("Unsafe dependency"));
    assert!(!task.body.contains("old data from the webhook"));
    assert_eq!(f.rules.observe(&repo(), &hint).await.unwrap(), 1);
    assert_eq!(
        f.store.get_task(task.id).await.unwrap().unwrap().status,
        TaskStatus::Cancelled
    );
    assert_eq!(f.rules.observe(&repo(), &hint).await.unwrap(), 0);
}

#[tokio::test]
async fn security_alert_reconcile_catches_up_newest_open_alerts() {
    let f = fixture().await;
    axle::service::settings::set(
        &*f.store,
        f.clock.now(),
        SettingScope::Project(f.project.id),
        "work.triggers",
        &json!({"security": {"on": "security_alert", "min_severity": "low"}}),
    )
    .await
    .unwrap();
    f.stub.get(
        "/repos/acme/web/dependabot/alerts?state=open&sort=created&direction=desc&per_page=20",
        vec![StubResponse::ok(
            json!([{"number": 11, "state": "open", "security_advisory": {
            "severity": "high", "summary": "Unsafe dependency"}}]),
        )],
    );
    f.stub.get(
        "/repos/acme/web/code-scanning/alerts?state=open&sort=created&direction=desc&per_page=20",
        vec![StubResponse::ok(json!([]))],
    );
    assert_eq!(f.rules.reconcile().await.unwrap(), 1);
    assert_eq!(f.rules.reconcile().await.unwrap(), 0);
    assert_eq!(f.tasks().await.len(), 1);
}

fn dependabot_alert(number: i64) -> serde_json::Value {
    json!({"number": number, "state": "open", "security_advisory": {
        "severity": "high", "summary": "Unsafe dependency"}})
}

/// Alert hosts of every task, sorted.
async fn alert_hosts(f: &Fixture) -> Vec<String> {
    let mut hosts = Vec::new();
    for task in f.tasks().await {
        for reference in f.store.list_external_refs_for_task(task.id).await.unwrap() {
            hosts.push(reference.host);
        }
    }
    hosts.sort();
    hosts
}

/// A security_alert rule and an open Dependabot list whose alert 22 has no state; `then`
/// is the list served on later reads.
async fn malformed_alert_fixture(then: Vec<serde_json::Value>) -> Fixture {
    let f = fixture().await;
    axle::service::settings::set(
        &*f.store,
        f.clock.now(),
        SettingScope::Project(f.project.id),
        "work.triggers",
        &json!({"security": {"on": "security_alert", "min_severity": "low"}}),
    )
    .await
    .unwrap();
    f.stub.get(
        "/repos/acme/web/dependabot/alerts?state=open&sort=created&direction=desc&per_page=20",
        vec![
            StubResponse::ok(json!([
                dependabot_alert(21),
                {"number": 22, "security_advisory": {"severity": "high", "summary": "No state"}},
                dependabot_alert(23)
            ])),
            StubResponse::ok(json!(then)),
        ],
    );
    f.stub.get(
        "/repos/acme/web/code-scanning/alerts?state=open&sort=created&direction=desc&per_page=20",
        vec![StubResponse::ok(json!([]))],
    );
    f
}

#[tokio::test]
async fn security_alert_reconcile_skips_a_malformed_alert() {
    let f = malformed_alert_fixture(vec![]).await;
    assert_eq!(f.rules.reconcile().await.unwrap(), 2);
    let p = f.project.id;
    assert_eq!(
        alert_hosts(&f).await,
        vec![
            format!("{p}/security/acme/web/dependabot/21"),
            format!("{p}/security/acme/web/dependabot/23"),
        ]
    );
}

#[tokio::test]
async fn security_alert_reconcile_retries_a_skipped_alert() {
    let f = malformed_alert_fixture(vec![
        dependabot_alert(21),
        dependabot_alert(22),
        dependabot_alert(23),
    ])
    .await;
    assert_eq!(f.rules.reconcile().await.unwrap(), 2);
    assert_eq!(f.rules.reconcile().await.unwrap(), 1);
    assert_eq!(f.tasks().await.len(), 3);
}

#[tokio::test]
async fn security_alert_webhook_skips_a_malformed_alert() {
    let f = fixture().await;
    axle::service::settings::set(
        &*f.store,
        f.clock.now(),
        SettingScope::Project(f.project.id),
        "work.triggers",
        &json!({"security": {"on": "security_alert", "min_severity": "low"}}),
    )
    .await
    .unwrap();
    f.stub.get(
        "/repos/acme/web/dependabot/alerts/31",
        vec![StubResponse::ok(json!({"number": 31}))],
    );
    f.stub.get(
        "/repos/acme/web/dependabot/alerts/32",
        vec![StubResponse::ok(dependabot_alert(32))],
    );
    let hints = vec![
        WebhookHint::Alert {
            kind: "dependabot".into(),
            number: 31,
        },
        WebhookHint::Alert {
            kind: "dependabot".into(),
            number: 32,
        },
    ];
    assert_eq!(f.rules.observe(&repo(), &hints).await.unwrap(), 1);
    assert_eq!(
        alert_hosts(&f).await,
        vec![format!("{}/security/acme/web/dependabot/32", f.project.id)]
    );
}

#[tokio::test]
async fn security_alert_webhook_fails_when_an_alert_cannot_be_re_read() {
    let f = fixture().await;
    axle::service::settings::set(
        &*f.store,
        f.clock.now(),
        SettingScope::Project(f.project.id),
        "work.triggers",
        &json!({"security": {"on": "security_alert", "min_severity": "low"}}),
    )
    .await
    .unwrap();
    f.stub.get(
        "/repos/acme/web/dependabot/alerts/41",
        vec![StubResponse::status(502)],
    );
    let hints = vec![WebhookHint::Alert {
        kind: "dependabot".into(),
        number: 41,
    }];
    // An error makes the forge worker retry the delivery instead of settling it.
    assert!(f.rules.observe(&repo(), &hints).await.is_err());
    assert!(f.tasks().await.is_empty());
}

#[tokio::test]
async fn security_alert_reconcile_catches_up_missed_closures() {
    let f = fixture().await;
    axle::service::settings::set(
        &*f.store,
        f.clock.now(),
        SettingScope::Project(f.project.id),
        "work.triggers",
        &json!({"security": {"on": "security_alert", "min_severity": "low"}}),
    )
    .await
    .unwrap();
    f.stub.get(
        "/repos/acme/web/dependabot/alerts/12",
        vec![
            StubResponse::ok(json!({"number": 12, "state": "open", "security_advisory": {
                "severity": "high", "summary": "Unsafe dependency"}})),
            StubResponse::ok(
                json!({"number": 12, "state": "dismissed", "security_advisory": {
                "severity": "high", "summary": "Unsafe dependency"}}),
            ),
        ],
    );
    let hint = vec![WebhookHint::Alert {
        kind: "dependabot".into(),
        number: 12,
    }];
    assert_eq!(f.rules.observe(&repo(), &hint).await.unwrap(), 1);
    let task = f.tasks().await.remove(0);
    f.stub.get(
        "/repos/acme/web/dependabot/alerts?state=open&sort=created&direction=desc&per_page=20",
        vec![StubResponse::ok(json!([]))],
    );
    f.stub.get(
        "/repos/acme/web/dependabot/alerts?state=auto_dismissed&sort=updated&direction=desc&per_page=20",
        vec![StubResponse::ok(json!([]))],
    );
    f.stub.get(
        "/repos/acme/web/dependabot/alerts?state=dismissed&sort=updated&direction=desc&per_page=20",
        vec![StubResponse::ok(
            json!([{"number": 12, "state": "dismissed", "security_advisory": {
            "severity": "high", "summary": "Unsafe dependency"}}]),
        )],
    );
    f.stub.get(
        "/repos/acme/web/dependabot/alerts?state=fixed&sort=updated&direction=desc&per_page=20",
        vec![StubResponse::ok(json!([]))],
    );
    f.stub.get(
        "/repos/acme/web/code-scanning/alerts?state=open&sort=created&direction=desc&per_page=20",
        vec![StubResponse::ok(json!([]))],
    );
    f.stub.get(
        "/repos/acme/web/code-scanning/alerts?state=closed&sort=updated&direction=desc&per_page=20",
        vec![StubResponse::ok(json!([]))],
    );

    assert_eq!(f.rules.reconcile().await.unwrap(), 1);
    assert_eq!(
        f.store.get_task(task.id).await.unwrap().unwrap().status,
        TaskStatus::Cancelled
    );
}

#[tokio::test]
async fn security_alert_identity_is_scoped_to_each_rule() {
    let f = fixture().await;
    axle::service::settings::set(
        &*f.store,
        f.clock.now(),
        SettingScope::Project(f.project.id),
        "work.triggers",
        &json!({
            "first": {"on": "security_alert", "title": "First alert task"},
            "second": {"on": "security_alert", "title": "Second alert task"}
        }),
    )
    .await
    .unwrap();
    f.stub.get(
        "/repos/acme/web/dependabot/alerts/7",
        vec![
            StubResponse::ok(json!({"number": 7, "state": "open", "security_advisory": {
                "severity": "high", "summary": "Unsafe dependency"}})),
            StubResponse::ok(json!({"number": 7, "state": "open", "security_advisory": {
                "severity": "high", "summary": "Unsafe dependency"}})),
        ],
    );
    let hint = vec![WebhookHint::Alert {
        kind: "dependabot".into(),
        number: 7,
    }];

    assert_eq!(f.rules.observe(&repo(), &hint).await.unwrap(), 2);
    let tasks = f.tasks().await;
    assert_eq!(tasks.len(), 2);
    let mut hosts = Vec::new();
    for task in tasks {
        hosts.extend(
            f.store
                .list_external_refs_for_task(task.id)
                .await
                .unwrap()
                .into_iter()
                .map(|reference| reference.host),
        );
    }
    hosts.sort();
    assert_eq!(
        hosts,
        vec![
            format!("{}/first/acme/web/dependabot/7", f.project.id),
            format!("{}/second/acme/web/dependabot/7", f.project.id),
        ]
    );
}
