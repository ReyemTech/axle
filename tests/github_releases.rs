//! The GitHub poller's release, tag and deployment work against the scripted stub, with a
//! fake clock: merged tasks move to Released when a release (or a matching tag) contains
//! their merge commit, and to Deployed when a successful deployment does.

#[allow(unused_macros)]
mod common;

use std::sync::{Arc, Mutex};

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::delivery::github::client::GithubClient;
use axle::delivery::github::credentials::{SecretToken, StaticToken};
use axle::delivery::github::poller::{LogSink, Poller};
use axle::domain::{
    DeliverySignal, DeliveryStage, DeliveryVersion, DeploySource, PrState, Project, ReleaseSource,
    SessionId, SignalKind, SignalOutcome, SignalSource, Task, TaskEventKind, TaskStatus,
};
use axle::http::AppState;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, Completion, NewTask};
use axle::store::{PrSnapshot, Store};
use common::github_stub::{GithubStub, StubResponse, fixtures};
use serde_json::{Value, json};
use time::macros::datetime;

const T0: time::OffsetDateTime = datetime!(2026-11-28 10:00 UTC);
/// When the PRs in these tests merged.
const MERGED_AT: &str = "2026-11-28T09:55:00Z";

/// A merged PR as GitHub returns it.
fn merged_pull(repo: &str, n: i64, merge_sha: &str) -> Value {
    json!({
        "number": n,
        "state": "closed",
        "title": format!("Change {n}"),
        "html_url": format!("https://github.com/{repo}/pull/{n}"),
        "merged_at": MERGED_AT,
        "merge_commit_sha": merge_sha,
        "head": { "ref": format!("feat/{n}"), "sha": format!("{n:04x}") },
        "base": { "ref": "main", "repo": { "default_branch": "main" } },
    })
}

struct Fx {
    stub: Arc<GithubStub>,
    store: Arc<dyn Store>,
    _db: common::TempDb,
    clock: Arc<TestClock>,
    state: AppState,
    poller: Poller,
    logs: Arc<Mutex<Vec<String>>>,
    owner: Resolved,
    project: Project,
    repo: String,
    /// The merged PRs the list returns: (number, merge SHA).
    merged: Mutex<Vec<(i64, String)>>,
}

const STAGES: [DeliveryStage; 4] = [
    DeliveryStage::InPr,
    DeliveryStage::Merged,
    DeliveryStage::Released,
    DeliveryStage::Deployed,
];

async fn fx_key(key: &str, env: &[(&str, &str)], stub: Option<Arc<GithubStub>>) -> Fx {
    let stub = match stub {
        Some(s) => s,
        None => Arc::new(GithubStub::start().await),
    };
    let (store, db) = common::sqlite_store().await;
    let clock = Arc::new(TestClock::new(T0));
    let url = stub.url.clone();
    let env: Vec<(String, String)> = env
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        "AXL_GITHUB_TOKEN" => Some("t0k".into()),
        "AXL_GITHUB_API_URL" => Some(url.clone()),
        other => env.iter().find(|(n, _)| n == other).map(|(_, v)| v.clone()),
    })
    .unwrap();
    let state = AppState::new(store.clone(), clock.clone(), config);
    let client = GithubClient::new(
        stub.url.clone(),
        Arc::new(StaticToken(Some(SecretToken::new("t0k".into())))),
        store.clone(),
        clock.clone(),
    );
    let logs: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink_logs = logs.clone();
    let sink: LogSink = Arc::new(move |l| sink_logs.lock().unwrap().push(l));
    let poller = Poller::new(&state, client, sink);
    let owner = agent(&state, &*store, &*clock, key).await;
    let project = owner.project.clone().unwrap();
    state
        .delivery
        .set_stages(&project, STAGES.to_vec())
        .await
        .unwrap();
    let repo = axle::delivery::links::repo_of_key(key).unwrap().to_string();
    let f = Fx {
        stub,
        store,
        _db: db,
        clock,
        state,
        poller,
        logs,
        owner,
        project,
        repo,
        merged: Mutex::new(Vec::new()),
    };
    f.sources(ReleaseSource::GithubReleases, None, DeploySource::None)
        .await;
    f
}

async fn fx() -> Fx {
    fx_key("github.com/acme/web", &[], None).await
}

async fn agent(state: &AppState, store: &dyn Store, clock: &dyn Clock, key: &str) -> Resolved {
    let (tok, _) = state.auth.create("test").await.unwrap();
    IdentityService::resolve(
        store,
        clock,
        IdentityInput {
            project_key: Some(key.into()),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: tok,
            folder: None,
        },
    )
    .await
    .unwrap()
}

fn path(repo: &str, rest: &str) -> String {
    format!("/repos/{repo}{rest}")
}

fn list_path(repo: &str) -> String {
    path(
        repo,
        "/pulls?state=all&sort=updated&direction=desc&per_page=50",
    )
}

impl Fx {
    fn p(&self, rest: &str) -> String {
        path(&self.repo, rest)
    }

    /// Sets the project's sources (and tag prefix) straight in the store.
    async fn sources(&self, release: ReleaseSource, prefix: Option<&str>, deploy: DeploySource) {
        set_sources(&*self.store, &self.project, release, prefix, deploy).await;
    }

    /// A task completed into `delivering` with PR `n`, then merged as `merge_sha` (one
    /// poller cycle reads the merge; its requests are cleared).
    async fn merged(&self, n: i64, merge_sha: &str) -> Task {
        let t = merged_task(&self.state, &self.owner, &self.project, &self.repo, n).await;
        self.merged.lock().unwrap().push((n, merge_sha.to_string()));
        self.script_list();
        self.poller.cycle().await;
        let now = self.task(&t).await;
        assert_eq!(now.delivery_stage, Some(DeliveryStage::Merged), "{n}");
        self.stub.clear();
        self.clock.advance(time::Duration::minutes(2));
        now
    }

    fn script_list(&self) {
        let pulls: Vec<Value> = self
            .merged
            .lock()
            .unwrap()
            .iter()
            .map(|(n, sha)| merged_pull(&self.repo, *n, sha))
            .collect();
        for (n, sha) in self.merged.lock().unwrap().iter() {
            self.stub.get(
                &self.p(&format!("/pulls/{n}")),
                vec![StubResponse::ok(merged_pull(&self.repo, *n, sha))],
            );
        }
        self.stub
            .get(&list_path(&self.repo), vec![StubResponse::ok(json!(pulls))]);
    }

    /// One more cycle, two minutes on; returns the paths it requested.
    async fn cycle(&self) -> Vec<String> {
        self.stub.clear();
        self.clock.advance(time::Duration::minutes(2));
        self.poller.cycle().await;
        self.stub.paths()
    }

    fn release_list(&self, releases: Vec<Value>) {
        self.stub.get(
            &self.p("/releases?per_page=20"),
            vec![StubResponse::ok(json!(releases))],
        );
    }

    fn commit(&self, git_ref: &str, sha: &str, date: &str) {
        self.stub.get(
            &self.p(&format!("/commits/{git_ref}")),
            vec![StubResponse::ok(fixtures::commit(sha, date))],
        );
    }

    fn compare(&self, base: &str, head: &str, status: &str, shas: &[&str], total: u32) {
        self.stub.get(
            &self.p(&format!("/compare/{base}...{head}")),
            vec![StubResponse::ok(fixtures::compare(status, shas, total))],
        );
    }

    async fn task(&self, t: &Task) -> Task {
        self.store.get_task(t.id).await.unwrap().unwrap()
    }

    async fn stage(&self, t: &Task) -> Option<DeliveryStage> {
        self.task(t).await.delivery_stage
    }

    /// The project's released and deployed signals, newest first (merges are logged too).
    async fn signals(&self) -> Vec<DeliverySignal> {
        stage_signals(&*self.store, self.project.id).await
    }

    async fn version(&self, v: &str) -> Option<DeliveryVersion> {
        self.store.get_version(self.project.id, v).await.unwrap()
    }
}

async fn stage_signals(store: &dyn Store, project: axle::domain::ProjectId) -> Vec<DeliverySignal> {
    store
        .recent_signals(project, 50)
        .await
        .unwrap()
        .into_iter()
        .filter(|s| matches!(s.kind, SignalKind::Released | SignalKind::Deployed))
        .collect()
}

async fn set_sources(
    store: &dyn Store,
    project: &Project,
    release: ReleaseSource,
    prefix: Option<&str>,
    deploy: DeploySource,
) {
    let mut d = store
        .get_project_delivery(project.id)
        .await
        .unwrap()
        .unwrap();
    d.release_source = release;
    d.tag_pattern = prefix.map(str::to_string);
    d.deploy_source = deploy;
    store.set_project_delivery(&d, None, None).await.unwrap();
}

async fn merged_task(
    state: &AppState,
    owner: &Resolved,
    project: &Project,
    repo: &str,
    n: i64,
) -> Task {
    let t = state
        .tasks
        .create(
            Caller::Agent(owner),
            NewTask {
                project_id: project.id,
                title: format!("task {n}"),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    state.tasks.claim(owner, t.id).await.unwrap();
    let done = state
        .tasks
        .complete(
            owner,
            t.id,
            Completion {
                summary: "shipped".into(),
                links: vec![format!("https://github.com/{repo}/pull/{n}")],
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(done.status, TaskStatus::Delivering);
    done
}

fn count(paths: &[String], needle: &str) -> usize {
    paths.iter().filter(|p| p.contains(needle)).count()
}

// ---- Releases and tags -------------------------------------------------------------------

#[tokio::test]
async fn release_moves_contained_tasks() {
    let f = fx().await;
    let a = f.merged(12, "a1a1").await;
    let b = f.merged(13, "b2b2").await;
    f.script_list();
    f.release_list(vec![fixtures::release(7, "v2.0.0", false, false)]);
    f.commit("v2.0.0", "f0f0", "2026-11-28T10:59:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 4);
    f.compare("b2b2", "f0f0", "behind", &[], 0);
    let paths = f.cycle().await;
    assert_eq!(
        f.stage(&a).await,
        Some(DeliveryStage::Released),
        "{paths:?}"
    );
    assert_eq!(f.stage(&b).await, Some(DeliveryStage::Merged));
    let v = f.version("v2.0.0").await.unwrap();
    assert_eq!(v.task_ids, vec![a.id]);
    assert_eq!(v.commit_sha.as_deref(), Some("f0f0"));
    assert_eq!(
        v.url.as_deref(),
        Some("https://github.com/acme/web/releases/tag/v2.0.0")
    );
    let s = f.signals().await;
    assert_eq!(s.len(), 1, "{s:?}");
    assert_eq!(s[0].source, SignalSource::Github);
    assert_eq!(s[0].outcome, SignalOutcome::Applied);
    assert_eq!(s[0].delivery_id.as_deref(), Some("github:release:7"));
    assert_eq!(s[0].matched, 1);
    // The next cycle reads the release list again and finds nothing new.
    let paths = f.cycle().await;
    assert_eq!(count(&paths, "/compare/"), 0, "{paths:?}");
    assert_eq!(f.signals().await.len(), 1);
}

#[tokio::test]
async fn prerelease_and_draft_ignored() {
    let f = fx().await;
    let a = f.merged(12, "a1a1").await;
    f.script_list();
    f.release_list(vec![
        fixtures::release(7, "v2.0.0-rc1", false, true),
        fixtures::release(8, "v2.0.0", true, false),
    ]);
    f.commit("v2.0.0", "f0f0", "2026-11-28T10:59:00Z");
    f.commit("v2.0.0-rc1", "f0f0", "2026-11-28T10:59:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 4);
    let paths = f.cycle().await;
    assert_eq!(count(&paths, "/releases?per_page=20"), 1, "{paths:?}");
    assert_eq!(count(&paths, "/commits/"), 0, "{paths:?}");
    assert_eq!(count(&paths, "/compare/"), 0, "{paths:?}");
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Merged));
    assert!(f.signals().await.is_empty());
}

#[tokio::test]
async fn draft_then_published() {
    let f = fx().await;
    let a = f.merged(12, "a1a1").await;
    let b = f.merged(13, "b2b2").await;
    f.script_list();
    f.release_list(vec![fixtures::release(7, "v2.0.0", true, false)]);
    f.commit("v2.0.0", "f0f0", "2026-11-28T10:59:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 4);
    f.compare("b2b2", "f0f0", "behind", &[], 0);
    f.cycle().await;
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Merged));
    assert!(f.signals().await.is_empty());
    f.release_list(vec![fixtures::release(7, "v2.0.0", false, false)]);
    f.cycle().await;
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Released));
    assert_eq!(f.stage(&b).await, Some(DeliveryStage::Merged));
    // Seen once: the next cycles compare nothing and log nothing more.
    for _ in 0..2 {
        let paths = f.cycle().await;
        assert_eq!(count(&paths, "/compare/"), 0, "{paths:?}");
    }
    let s = f.signals().await;
    assert_eq!(s.len(), 1, "{s:?}");
}

#[tokio::test]
async fn monorepo_prefix_scopes_releases() {
    let stub = Arc::new(GithubStub::start().await);
    let web = fx_key("github.com/acme/mono/web", &[], Some(stub.clone())).await;
    // The second project shares the first one's server and store.
    let api_owner = agent(
        &web.state,
        &*web.store,
        &*web.clock,
        "github.com/acme/mono/api",
    )
    .await;
    let api = api_owner.project.clone().unwrap();
    web.state
        .delivery
        .set_stages(&api, STAGES.to_vec())
        .await
        .unwrap();
    web.sources(
        ReleaseSource::GithubReleases,
        Some("web-v*"),
        DeploySource::None,
    )
    .await;
    set_sources(
        &*web.store,
        &api,
        ReleaseSource::GithubReleases,
        Some("api-v*"),
        DeploySource::None,
    )
    .await;
    let early = T0 - time::Duration::hours(2);
    for (project, version, sha) in [
        (&web.project, "web-v1.0.0", "1111"),
        (&api, "api-v1.0.0", "2222"),
    ] {
        web.store
            .record_version(&DeliveryVersion {
                project_id: project.id,
                version: version.into(),
                commit_sha: Some(sha.into()),
                url: None,
                released_at: early,
                task_ids: Vec::new(),
            })
            .await
            .unwrap();
    }
    let w = web.merged(12, "a1a1").await;
    let a = merged_task(&web.state, &api_owner, &api, "acme/mono", 13).await;
    web.merged.lock().unwrap().push((13, "b2b2".into()));
    web.script_list();
    web.cycle().await;
    assert_eq!(web.stage(&a).await, Some(DeliveryStage::Merged));
    web.release_list(vec![
        fixtures::release(9, "web-v2.0.0", false, false),
        fixtures::release(3, "v0.1.0", false, false),
    ]);
    web.commit("web-v2.0.0", "f0f0", "2026-11-28T10:59:00Z");
    // The repo's commits since the previous web release list both merges.
    web.compare("1111", "f0f0", "ahead", &["a1a1", "b2b2", "f0f0"], 3);
    let paths = web.cycle().await;
    assert_eq!(
        web.stage(&w).await,
        Some(DeliveryStage::Released),
        "{paths:?}"
    );
    assert_eq!(web.stage(&a).await, Some(DeliveryStage::Merged));
    assert_eq!(count(&paths, "/compare/1111...f0f0"), 1, "{paths:?}");
    assert_eq!(count(&paths, "/compare/"), 1, "{paths:?}");
    assert_eq!(
        count(&paths, "/releases?per_page=20"),
        1,
        "one list read for both"
    );
    assert_eq!(count(&paths, "v0.1.0"), 0, "{paths:?}");
    assert!(
        web.store
            .get_version(api.id, "web-v2.0.0")
            .await
            .unwrap()
            .is_none()
    );
    assert!(stage_signals(&*web.store, api.id).await.is_empty());
}

#[tokio::test]
async fn tags_source() {
    let f = fx().await;
    f.sources(ReleaseSource::GithubTags, Some("v*"), DeploySource::None)
        .await;
    let a = f.merged(12, "a1a1").await;
    f.script_list();
    f.stub.get(
        &f.p("/tags?per_page=50"),
        vec![StubResponse::ok(json!([
            fixtures::tag("v1.2.0", "f0f0"),
            fixtures::tag("nightly", "eeee"),
            fixtures::tag("v1.1.0", "dddd"),
        ]))],
    );
    f.commit("f0f0", "f0f0", "2026-11-28T10:30:00Z");
    // An old tag, committed before the merge: never compared.
    f.commit("dddd", "dddd", "2026-11-20T10:30:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 2);
    let paths = f.cycle().await;
    assert_eq!(
        f.stage(&a).await,
        Some(DeliveryStage::Released),
        "{paths:?}"
    );
    assert_eq!(count(&paths, "/releases"), 0);
    assert_eq!(count(&paths, "eeee"), 0, "the prefix rules nightly out");
    assert_eq!(count(&paths, "/compare/"), 1, "{paths:?}");
    let v = f.version("v1.2.0").await.unwrap();
    assert_eq!(v.task_ids, vec![a.id]);
    assert!(f.version("v1.1.0").await.is_none());
    let s = f.signals().await;
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].delivery_id.as_deref(), Some("github:tag:v1.2.0"));
}

#[tokio::test]
async fn old_releases_not_replayed() {
    let f = fx().await;
    let a = f.merged(12, "a1a1").await;
    f.script_list();
    f.release_list(vec![
        fixtures::release_at(5, "v1.9.0", "2026-11-28T09:00:00Z"),
        fixtures::release_at(4, "v1.8.0", "2026-11-01T09:00:00Z"),
    ]);
    f.commit("v1.9.0", "f0f0", "2026-11-28T09:00:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 4);
    let paths = f.cycle().await;
    assert_eq!(count(&paths, "/commits/"), 0, "{paths:?}");
    assert_eq!(count(&paths, "/compare/"), 0, "{paths:?}");
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Merged));
    assert!(f.signals().await.is_empty());
    assert!(f.version("v1.9.0").await.is_none());
}

#[tokio::test]
async fn no_release_requests_when_nothing_waits() {
    let f = fx().await;
    // In PR, not merged: nothing waits for Released.
    let t = merged_task(&f.state, &f.owner, &f.project, &f.repo, 12).await;
    let open = json!({
        "number": 12, "state": "open", "title": "x",
        "html_url": "https://github.com/acme/web/pull/12", "merged_at": null,
        "merge_commit_sha": null, "head": { "ref": "feat/x", "sha": "aa1" },
        "base": { "ref": "main", "repo": { "default_branch": "main" } },
    });
    f.stub
        .get(&list_path(&f.repo), vec![StubResponse::ok(json!([open]))]);
    f.release_list(vec![fixtures::release(7, "v2.0.0", false, false)]);
    for _ in 0..2 {
        let paths = f.cycle().await;
        assert_eq!(count(&paths, "/releases"), 0, "{paths:?}");
        assert_eq!(count(&paths, "/deployments"), 0, "{paths:?}");
    }
    assert_eq!(f.stage(&t).await, Some(DeliveryStage::InPr));
    // Released off (the project ends at Merged): a merged task waits for nothing.
    let g = fx().await;
    g.state
        .delivery
        .set_stages(&g.project, vec![DeliveryStage::InPr, DeliveryStage::Merged])
        .await
        .unwrap();
    let t = merged_task(&g.state, &g.owner, &g.project, &g.repo, 12).await;
    g.merged.lock().unwrap().push((12, "a1a1".into()));
    g.script_list();
    g.release_list(vec![fixtures::release(7, "v2.0.0", false, false)]);
    let paths = g.cycle().await;
    assert_eq!(g.task(&t).await.status, TaskStatus::Done);
    let paths2 = g.cycle().await;
    assert_eq!(count(&paths, "/releases") + count(&paths2, "/releases"), 0);
}

/// The retry ruling: a release whose compares the cap cut short moves the tasks it could
/// check, and the next cycle checks the rest against the same release and moves them too.
#[tokio::test]
async fn deferred_tasks_retry_against_the_same_release() {
    let f = fx_key(
        "github.com/acme/web",
        &[("AXL_GITHUB_MAX_REQUESTS_PER_CYCLE", "4")],
        None,
    )
    .await;
    let a = f.merged(12, "a1a1").await;
    let b = f.merged(13, "b2b2").await;
    f.script_list();
    f.release_list(vec![fixtures::release(7, "v2.0.0", false, false)]);
    f.commit("v2.0.0", "f0f0", "2026-11-28T10:59:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 4);
    f.compare("b2b2", "f0f0", "ahead", &[], 3);
    // The list, the release list, the tag's commit and one compare: the cap.
    let paths = f.cycle().await;
    assert_eq!(paths.len(), 4, "{paths:?}");
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Released));
    assert_eq!(f.stage(&b).await, Some(DeliveryStage::Merged));
    let s = f.signals().await;
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].delivery_id, None, "not seen yet: retried next cycle");
    let paths = f.cycle().await;
    assert_eq!(
        f.stage(&b).await,
        Some(DeliveryStage::Released),
        "{paths:?}"
    );
    assert_eq!(count(&paths, "/compare/a1a1"), 0, "{paths:?}");
    assert_eq!(
        count(&paths, "/commits/"),
        0,
        "the tag's commit is remembered"
    );
    let v = f.version("v2.0.0").await.unwrap();
    assert_eq!(v.task_ids, vec![a.id, b.id]);
    let s = f.signals().await;
    assert_eq!(s.len(), 2);
    assert_eq!(s[0].delivery_id.as_deref(), Some("github:release:7"));
    assert_eq!(s[0].outcome, SignalOutcome::Applied);
    // Seen now: nothing more.
    let paths = f.cycle().await;
    assert_eq!(count(&paths, "/compare/"), 0, "{paths:?}");
    assert_eq!(f.signals().await.len(), 2);
    let _ = (&f.logs, TaskEventKind::Delivered);
}

// ---- Deployments -------------------------------------------------------------------------

impl Fx {
    fn deployments(&self, list: Vec<Value>) {
        self.stub.get(
            &self.p("/deployments?per_page=30"),
            vec![StubResponse::ok(json!(list))],
        );
    }

    fn statuses(&self, id: i64, states: &[&str]) {
        self.stub.get(
            &self.p(&format!("/deployments/{id}/statuses?per_page=1")),
            states
                .iter()
                .map(|s| StubResponse::ok(fixtures::deployment_status(s)))
                .collect(),
        );
    }

    async fn deploy_fx(&self) {
        self.sources(ReleaseSource::None, None, DeploySource::GithubDeployments)
            .await;
    }
}

#[tokio::test]
async fn deployment_to_required_env_moves() {
    let f = fx().await;
    f.deploy_fx().await;
    let a = f.merged(12, "a1a1").await;
    let b = f.merged(13, "b2b2").await;
    f.script_list();
    f.deployments(vec![fixtures::deployment(5, "f0f0", "main", "production")]);
    f.statuses(5, &["success"]);
    f.compare("a1a1", "f0f0", "ahead", &[], 2);
    f.compare("b2b2", "f0f0", "diverged", &[], 2);
    let paths = f.cycle().await;
    let now = f.task(&a).await;
    assert_eq!(
        now.delivery_stage,
        Some(DeliveryStage::Deployed),
        "{paths:?}"
    );
    assert_eq!(now.status, TaskStatus::Done, "Deployed is the last stage");
    assert!(now.done_at.is_some());
    assert_eq!(f.stage(&b).await, Some(DeliveryStage::Merged));
    let s = f.signals().await;
    assert_eq!(s.len(), 1, "{s:?}");
    assert_eq!(s[0].delivery_id.as_deref(), Some("github:deployment:5"));
    assert_eq!(s[0].environment.as_deref(), Some("production"));
    assert_eq!(s[0].url.as_deref(), Some("https://web.example.com"));
    assert_eq!(s[0].source, SignalSource::Github);
}

#[tokio::test]
async fn environment_case_insensitive() {
    let f = fx().await;
    f.deploy_fx().await;
    let a = f.merged(12, "a1a1").await;
    f.script_list();
    f.deployments(vec![fixtures::deployment(5, "f0f0", "main", "Production")]);
    f.statuses(5, &["success"]);
    f.compare("a1a1", "f0f0", "ahead", &[], 2);
    f.cycle().await;
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Deployed));
}

#[tokio::test]
async fn other_environment_noted() {
    let f = fx().await;
    f.deploy_fx().await;
    let a = f.merged(12, "a1a1").await;
    f.store
        .record_version(&DeliveryVersion {
            project_id: f.project.id,
            version: "v1.4.2".into(),
            commit_sha: Some("f0f0".into()),
            url: None,
            released_at: T0,
            task_ids: vec![a.id],
        })
        .await
        .unwrap();
    f.script_list();
    f.deployments(vec![fixtures::deployment(5, "f0f0", "v1.4.2", "staging")]);
    f.statuses(5, &["success"]);
    let paths = f.cycle().await;
    assert_eq!(count(&paths, "/compare/"), 0, "{paths:?}");
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Merged));
    let events = f.store.task_events(a.id).await.unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.kind == TaskEventKind::EnvironmentDeployed),
        "{events:?}"
    );
    let s = f.signals().await;
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].environment.as_deref(), Some("staging"));
}

#[tokio::test]
async fn deployment_counts_on_success_once() {
    let f = fx().await;
    f.deploy_fx().await;
    let a = f.merged(12, "a1a1").await;
    let b = f.merged(13, "b2b2").await;
    f.script_list();
    f.deployments(vec![fixtures::deployment(5, "f0f0", "main", "production")]);
    f.statuses(5, &["in_progress", "success", "failure"]);
    f.compare("a1a1", "f0f0", "ahead", &[], 2);
    f.compare("b2b2", "f0f0", "behind", &[], 0);
    let paths = f.cycle().await;
    assert_eq!(count(&paths, "/statuses"), 1, "{paths:?}");
    assert_eq!(count(&paths, "/compare/"), 0, "{paths:?}");
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Merged));
    assert!(f.signals().await.is_empty());
    let paths = f.cycle().await;
    assert_eq!(
        f.stage(&a).await,
        Some(DeliveryStage::Deployed),
        "{paths:?}"
    );
    assert_eq!(f.stage(&b).await, Some(DeliveryStage::Merged));
    assert_eq!(f.signals().await.len(), 1);
    // Seen: a later failure status is never read and moves nothing back.
    let paths = f.cycle().await;
    assert_eq!(count(&paths, "/statuses"), 0, "{paths:?}");
    assert_eq!(count(&paths, "/compare/"), 0, "{paths:?}");
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Deployed));
    assert_eq!(f.signals().await.len(), 1);
}

#[tokio::test]
async fn deploy_by_version_ref() {
    let f = fx().await;
    f.deploy_fx().await;
    let a = f.merged(12, "a1a1").await;
    f.store
        .record_version(&DeliveryVersion {
            project_id: f.project.id,
            version: "v1.4.2".into(),
            commit_sha: Some("f0f0".into()),
            url: None,
            released_at: T0,
            task_ids: vec![a.id],
        })
        .await
        .unwrap();
    f.script_list();
    f.deployments(vec![fixtures::deployment(
        5,
        "f0f0",
        "v1.4.2",
        "production",
    )]);
    f.statuses(5, &["success"]);
    let paths = f.cycle().await;
    assert_eq!(count(&paths, "/compare/"), 0, "{paths:?}");
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Deployed));
}

#[tokio::test]
async fn deploy_implies_release() {
    let f = fx().await;
    f.deploy_fx().await;
    let a = f.merged(12, "a1a1").await;
    f.script_list();
    f.deployments(vec![fixtures::deployment(5, "a1a1", "main", "production")]);
    f.statuses(5, &["success"]);
    f.compare("a1a1", "a1a1", "identical", &[], 0);
    f.cycle().await;
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Deployed));
    let stages = f.store.task_stages(a.id).await.unwrap();
    let released = stages
        .iter()
        .find(|s| s.stage == DeliveryStage::Released)
        .expect("Released recorded");
    assert!(released.implied);
}

// ---- The cycle cap -----------------------------------------------------------------------

#[tokio::test]
async fn cycle_cap_covers_release_and_deploy_work() {
    let f = fx_key(
        "github.com/acme/web",
        &[("AXL_GITHUB_MAX_REQUESTS_PER_CYCLE", "3")],
        None,
    )
    .await;
    let a = f.merged(12, "a1a1").await;
    f.script_list();
    f.release_list(vec![fixtures::release(7, "v2.0.0", false, false)]);
    f.commit("v2.0.0", "f0f0", "2026-11-28T10:59:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 4);
    // The PR list, the release list and the tag's commit fill the cap.
    f.stub.clear();
    f.clock.advance(time::Duration::minutes(2));
    let report = f.poller.cycle().await;
    assert_eq!(report.requests, 3, "{:?}", f.stub.paths());
    assert_eq!(f.stub.paths().len(), 3);
    assert!(report.deferred > 0);
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Merged));
    // The compare goes out next cycle, still under the cap.
    f.stub.clear();
    f.clock.advance(time::Duration::minutes(2));
    let report = f.poller.cycle().await;
    assert!(report.requests <= 3, "{:?}", f.stub.paths());
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Released));
}

#[tokio::test]
async fn release_work_round_robins_with_prs() {
    let f = fx_key(
        "github.com/acme/web",
        &[("AXL_GITHUB_MAX_REQUESTS_PER_CYCLE", "2")],
        None,
    )
    .await;
    let a = f.merged(12, "a1a1").await;
    // An open PR in review keeps PR, CI and review work coming every cycle.
    let open = merged_task(&f.state, &f.owner, &f.project, &f.repo, 14).await;
    let open_pull = json!({
        "number": 14, "state": "open", "title": "x",
        "html_url": "https://github.com/acme/web/pull/14", "merged_at": null,
        "merge_commit_sha": null, "head": { "ref": "feat/y", "sha": "cc11" },
        "base": { "ref": "main", "repo": { "default_branch": "main" } },
    });
    let mut pulls = vec![merged_pull(&f.repo, 12, "a1a1"), open_pull.clone()];
    pulls.reverse();
    f.stub
        .get(&list_path(&f.repo), vec![StubResponse::ok(json!(pulls))]);
    f.stub
        .get(&f.p("/pulls/14"), vec![StubResponse::ok(open_pull)]);
    for rest in [
        "/commits/cc11/check-runs?per_page=100",
        "/pulls/14/reviews?per_page=100",
        "/pulls/14/comments?sort=created&direction=desc&per_page=100",
        "/issues/14/comments?per_page=100",
        "/pulls/14/files?per_page=100",
    ] {
        f.stub.get(&f.p(rest), vec![StubResponse::ok(json!([]))]);
    }
    f.stub.get(
        &f.p("/commits/cc11/check-runs?per_page=100"),
        vec![StubResponse::ok(json!({ "check_runs": [] }))],
    );
    f.stub.get(
        &f.p("/commits/cc11/status?per_page=100"),
        vec![StubResponse::ok(
            json!({ "state": "pending", "statuses": [] }),
        )],
    );
    f.release_list(vec![fixtures::release(7, "v2.0.0", false, false)]);
    f.commit("v2.0.0", "f0f0", "2026-11-28T10:59:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 4);
    let mut all = Vec::new();
    for _ in 0..12 {
        f.stub.clear();
        f.clock.advance(time::Duration::minutes(2));
        let report = f.poller.cycle().await;
        assert!(report.requests <= 2);
        all.extend(f.stub.paths());
        if f.stage(&a).await == Some(DeliveryStage::Released) {
            break;
        }
    }
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Released), "{all:?}");
    assert!(
        count(&all, "/check-runs") > 0,
        "PR work was not starved: {all:?}"
    );
    assert_eq!(f.stage(&open).await, Some(DeliveryStage::InPr));
}

#[tokio::test]
async fn conditional_release_listing() {
    let f = fx().await;
    let a = f.merged(12, "a1a1").await;
    let b = f.merged(13, "b2b2").await;
    f.script_list();
    f.stub.get(
        &f.p("/releases?per_page=20"),
        vec![
            StubResponse::ok(json!([fixtures::release(7, "v2.0.0", false, false)]))
                .etag("\"r1\"")
                .conditional(),
        ],
    );
    f.commit("v2.0.0", "f0f0", "2026-11-28T10:59:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 4);
    f.compare("b2b2", "f0f0", "behind", &[], 0);
    f.cycle().await;
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Released));
    let paths = f.cycle().await;
    let read = f
        .stub
        .requests()
        .into_iter()
        .find(|r| r.path_and_query.ends_with("/releases?per_page=20"))
        .expect("the list is read again while a task waits");
    assert_eq!(read.if_none_match.as_deref(), Some("\"r1\""));
    assert_eq!(count(&paths, "/compare/"), 0, "{paths:?}");
    assert_eq!(count(&paths, "/commits/v2.0.0"), 0, "{paths:?}");
    assert_eq!(f.stage(&b).await, Some(DeliveryStage::Merged));
}

#[tokio::test]
async fn tag_names_with_dot_segments_are_never_requested() {
    let f = fx().await;
    let a = f.merged(12, "a1a1").await;
    f.script_list();
    f.release_list(vec![
        fixtures::release(7, "v1/../../../other/repo", false, false),
        fixtures::release(8, "./v2", false, false),
        fixtures::release(9, "v3//x", false, false),
    ]);
    let paths = f.cycle().await;
    assert_eq!(count(&paths, "/commits/"), 0, "{paths:?}");
    assert_eq!(count(&paths, "/compare/"), 0, "{paths:?}");
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Merged));
}

/// Codex P2: with a cap of 2, a stored previous release and a cut-off range compare, the
/// range compare took the one request left after the list every cycle and no task ever got
/// its own compare. It is read once per release now; retries go straight to the tasks.
#[tokio::test]
async fn low_cap_fallback_progresses_past_a_cut_off_range() {
    let f = fx_key(
        "github.com/acme/web",
        &[("AXL_GITHUB_MAX_REQUESTS_PER_CYCLE", "2")],
        None,
    )
    .await;
    f.store
        .record_version(&DeliveryVersion {
            project_id: f.project.id,
            version: "v1.0.0".into(),
            commit_sha: Some("1111".into()),
            url: None,
            released_at: T0 - time::Duration::hours(2),
            task_ids: Vec::new(),
        })
        .await
        .unwrap();
    let a = merged_task(&f.state, &f.owner, &f.project, &f.repo, 12).await;
    let b = merged_task(&f.state, &f.owner, &f.project, &f.repo, 13).await;
    f.merged.lock().unwrap().push((12, "a1a1".into()));
    f.merged.lock().unwrap().push((13, "b2b2".into()));
    f.script_list();
    for _ in 0..10 {
        f.cycle().await;
        if f.stage(&a).await == Some(DeliveryStage::Merged)
            && f.stage(&b).await == Some(DeliveryStage::Merged)
        {
            break;
        }
    }
    assert_eq!(f.stage(&b).await, Some(DeliveryStage::Merged));
    f.release_list(vec![fixtures::release(7, "v2.0.0", false, false)]);
    f.commit("v2.0.0", "f0f0", "2026-11-28T10:59:00Z");
    let listed: Vec<String> = (0..250).map(|i| format!("{i:040x}")).collect();
    let refs: Vec<&str> = listed.iter().map(String::as_str).collect();
    f.compare("1111", "f0f0", "ahead", &refs, 400);
    f.compare("a1a1", "f0f0", "ahead", &[], 4);
    f.compare("b2b2", "f0f0", "ahead", &[], 3);
    let mut all = Vec::new();
    for _ in 0..20 {
        all.extend(f.cycle().await);
        if f.stage(&b).await == Some(DeliveryStage::Released) {
            break;
        }
    }
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Released), "{all:?}");
    assert_eq!(f.stage(&b).await, Some(DeliveryStage::Released), "{all:?}");
    assert_eq!(count(&all, "/compare/1111...f0f0"), 1, "{all:?}");
    let v = f.version("v2.0.0").await.unwrap();
    assert_eq!(v.task_ids, vec![a.id, b.id]);
}

/// Codex P2: a list applied for one project's releases answered `304` for a project that
/// started reading it later, which then never saw it. The applied state names the projects
/// (and settings) it was applied for; a new one reads the list in full.
#[tokio::test]
async fn a_project_joining_a_list_reads_it_in_full() {
    let stub = Arc::new(GithubStub::start().await);
    let web = fx_key("github.com/acme/mono/web", &[], Some(stub.clone())).await;
    let api_owner = agent(
        &web.state,
        &*web.store,
        &*web.clock,
        "github.com/acme/mono/api",
    )
    .await;
    let api = api_owner.project.clone().unwrap();
    web.state
        .delivery
        .set_stages(&api, STAGES.to_vec())
        .await
        .unwrap();
    web.sources(
        ReleaseSource::GithubReleases,
        Some("web-v*"),
        DeploySource::None,
    )
    .await;
    set_sources(
        &*web.store,
        &api,
        ReleaseSource::None,
        None,
        DeploySource::None,
    )
    .await;
    let w = web.merged(12, "a1a1").await;
    let a = merged_task(&web.state, &api_owner, &api, "acme/mono", 13).await;
    web.merged.lock().unwrap().push((13, "b2b2".into()));
    web.script_list();
    web.cycle().await;
    assert_eq!(web.stage(&a).await, Some(DeliveryStage::Merged));
    web.stub.get(
        &web.p("/releases?per_page=20"),
        vec![
            StubResponse::ok(json!([
                fixtures::release(10, "api-v2.0.0", false, false),
                fixtures::release(9, "web-v2.0.0", false, false),
            ]))
            .etag("\"r1\"")
            .conditional(),
        ],
    );
    web.commit("web-v2.0.0", "f0f0", "2026-11-28T10:59:00Z");
    web.commit("api-v2.0.0", "e0e0", "2026-11-28T10:59:00Z");
    web.compare("a1a1", "f0f0", "ahead", &[], 2);
    web.compare("b2b2", "e0e0", "ahead", &[], 2);
    web.cycle().await;
    assert_eq!(web.stage(&w).await, Some(DeliveryStage::Released));
    assert_eq!(web.stage(&a).await, Some(DeliveryStage::Merged));
    // `api` turns GitHub releases on: the list it never read must not answer `304`.
    set_sources(
        &*web.store,
        &api,
        ReleaseSource::GithubReleases,
        Some("api-v*"),
        DeploySource::None,
    )
    .await;
    web.cycle().await;
    let read = web
        .stub
        .requests()
        .into_iter()
        .find(|r| r.path_and_query.ends_with("/releases?per_page=20"))
        .expect("the list is read for api");
    assert_eq!(read.if_none_match, None, "read in full for the new project");
    assert_eq!(web.stage(&a).await, Some(DeliveryStage::Released));
}

/// Codex P2 (round 2): a task whose merge Axle records after a release was already applied
/// for another task (its PR read deferred, or a merged PR linked late) is still checked
/// against that release, and moves when the release contains it.
#[tokio::test]
async fn a_merge_recorded_after_a_release_is_checked_against_it() {
    let f = fx().await;
    let a = f.merged(12, "a1a1").await;
    f.script_list();
    f.stub.get(
        &f.p("/releases?per_page=20"),
        vec![
            StubResponse::ok(json!([fixtures::release(7, "v2.0.0", false, false)]))
                .etag("\"r1\"")
                .conditional(),
        ],
    );
    f.commit("v2.0.0", "f0f0", "2026-11-28T10:59:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 4);
    f.cycle().await;
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Released));
    assert_eq!(f.signals().await.len(), 1);
    // B merged before v2.0.0 was published, but Axle records its merge only now.
    let b = merged_task(&f.state, &f.owner, &f.project, &f.repo, 13).await;
    f.merged.lock().unwrap().push((13, "b2b2".into()));
    f.script_list();
    f.compare("b2b2", "f0f0", "ahead", &[], 3);
    let mut all = Vec::new();
    for _ in 0..3 {
        all.extend(f.cycle().await);
        if f.stage(&b).await == Some(DeliveryStage::Released) {
            break;
        }
    }
    assert_eq!(f.stage(&b).await, Some(DeliveryStage::Released), "{all:?}");
    assert_eq!(count(&all, "/compare/b2b2...f0f0"), 1, "{all:?}");
    assert_eq!(count(&all, "/compare/a1a1"), 0, "{all:?}");
    let v = f.version("v2.0.0").await.unwrap();
    assert_eq!(v.task_ids, vec![a.id, b.id]);
    // The release's own delivery id stays the one settled signal; the late move adds one
    // without an id.
    let s = f.signals().await;
    assert_eq!(s.len(), 2, "{s:?}");
    assert_eq!(s[0].delivery_id, None);
    assert_eq!(s[0].outcome, SignalOutcome::Applied);
    assert_eq!(s[1].delivery_id.as_deref(), Some("github:release:7"));
}

async fn set_merged_snapshot(f: &Fx, n: i64, sha: &str) {
    f.store
        .update_pr_snapshot(
            &PrSnapshot {
                repo: f.repo.clone(),
                number: n,
                state: PrState::Merged,
                title: format!("Change {n}"),
                head_ref: format!("feat/{n}"),
                head_sha: format!("{n:04x}"),
                base_ref: "main".into(),
                default_branch: Some("main".into()),
                merged_at: Some(datetime!(2026-11-28 09:55 UTC)),
                merge_commit_sha: Some(sha.into()),
                mergeable: None,
            },
            f.clock.now(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn a_settled_release_reconciles_merges_recorded_before_and_after_it() {
    let f = fx().await;
    f.state
        .delivery
        .set_stages(&f.project, STAGES[..3].to_vec())
        .await
        .unwrap();
    let a = f.merged(12, "a1a1").await;
    let b = merged_task(&f.state, &f.owner, &f.project, &f.repo, 13).await;
    set_merged_snapshot(&f, 13, "b2b2").await;
    assert_eq!(f.stage(&b).await, Some(DeliveryStage::InPr));
    f.clock.advance(time::Duration::hours(2));
    // The release was previously processed without either task. A's recorded merge
    // predates the signal, and B's merged PR snapshot never advanced its task.
    f.state
        .delivery
        .apply_release(axle::delivery::signal::ReleaseSignal {
            project: f.project.id,
            version: "v2.0.0".into(),
            sha: Some("f0f0".into()),
            url: None,
            tasks: Vec::new(),
            merge_shas: Vec::new(),
            source: SignalSource::Github,
            delivery_id: Some("github:release:7".into()),
        })
        .await
        .unwrap();
    f.script_list();
    f.stub.get(
        &f.p("/pulls/13"),
        vec![StubResponse::ok(merged_pull(&f.repo, 13, "b2b2"))],
    );
    f.release_list(vec![fixtures::release(7, "v2.0.0", false, false)]);
    f.commit("v2.0.0", "f0f0", "2026-11-28T10:59:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 4);
    f.compare("b2b2", "f0f0", "ahead", &[], 3);

    let paths = f.cycle().await;
    assert!(paths.contains(&f.p("/pulls/13")), "{paths:?}");
    for t in [&a, &b] {
        let task = f.task(t).await;
        assert_eq!(task.status, TaskStatus::Done, "{task:?} {paths:?}");
        assert!(task.done_at.is_some());
        let stages = f.store.task_stages(t.id).await.unwrap();
        assert_eq!(
            stages.iter().map(|s| s.stage).collect::<Vec<_>>(),
            STAGES[..3]
        );
        assert!(!stages[1].implied, "{stages:?}");
        assert!(!stages[2].implied, "{stages:?}");
    }
    let v = f.version("v2.0.0").await.unwrap();
    assert!(v.task_ids.contains(&a.id) && v.task_ids.contains(&b.id));
    let signals = f.signals().await;
    assert_eq!(signals.len(), 2, "{signals:?}");
    assert_eq!(signals[0].delivery_id, None);
    assert_eq!(signals[1].delivery_id.as_deref(), Some("github:release:7"));
    assert_eq!(count(&f.cycle().await, "/compare/"), 0);
    assert_eq!(f.signals().await, signals);
}

#[tokio::test]
async fn a_corrected_merge_commit_rechecks_an_unchanged_release_list() {
    let f = fx().await;
    let t = merged_task(&f.state, &f.owner, &f.project, &f.repo, 12).await;
    set_merged_snapshot(&f, 12, "a1a1").await;
    // A manual merge stage has no pinned SHA. The poller follows the PR snapshot.
    f.state.delivery.advance(t.id).await.unwrap();
    f.script_list();
    f.stub.get(
        &f.p("/releases?per_page=20"),
        vec![
            StubResponse::ok(json!([fixtures::release(7, "v2.0.0", false, false)]))
                .etag("\"r1\"")
                .conditional(),
        ],
    );
    f.commit("v2.0.0", "f0f0", "2026-11-28T10:59:00Z");
    f.compare("a1a1", "f0f0", "behind", &[], 0);
    let before = f.cycle().await;
    assert_eq!(count(&before, "/compare/a1a1...f0f0"), 1, "{before:?}");
    assert_eq!(f.stage(&t).await, Some(DeliveryStage::Merged));

    set_merged_snapshot(&f, 12, "b2b2").await;
    f.compare("b2b2", "f0f0", "ahead", &[], 3);
    let after = f.cycle().await;
    assert_eq!(count(&after, "/compare/b2b2...f0f0"), 1, "{after:?}");
    assert_eq!(f.stage(&t).await, Some(DeliveryStage::Released));
    assert_eq!(f.version("v2.0.0").await.unwrap().task_ids, [t.id]);
    assert_eq!(count(&f.cycle().await, "/compare/"), 0);
}

#[tokio::test]
async fn a_recorded_version_finishes_a_task_left_at_merged() {
    let f = fx().await;
    let t = f.merged(12, "a1a1").await;
    // A release poll wrote its version, then was interrupted before the task moved.
    f.store
        .record_version(&DeliveryVersion {
            project_id: f.project.id,
            version: "v2.0.0".into(),
            commit_sha: Some("f0f0".into()),
            url: None,
            released_at: f.clock.now(),
            task_ids: vec![t.id],
        })
        .await
        .unwrap();
    f.script_list();
    f.release_list(vec![fixtures::release(7, "v2.0.0", false, false)]);
    f.commit("v2.0.0", "f0f0", "2026-11-28T10:59:00Z");

    let paths = f.cycle().await;
    assert_eq!(count(&paths, "/compare/"), 0, "{paths:?}");
    assert_eq!(f.stage(&t).await, Some(DeliveryStage::Released));
    assert_eq!(f.version("v2.0.0").await.unwrap().task_ids, [t.id]);
    assert_eq!(f.signals().await.len(), 1);
    assert_eq!(count(&f.cycle().await, "/compare/"), 0);
    assert_eq!(f.signals().await.len(), 1);
}

#[tokio::test]
async fn startup_finishes_a_delivering_task_at_its_final_release_stage() {
    let f = fx().await;
    f.state
        .delivery
        .set_stages(&f.project, STAGES[..3].to_vec())
        .await
        .unwrap();
    let t = merged_task(&f.state, &f.owner, &f.project, &f.repo, 12).await;
    let db = common::RawDb::sqlite(&f._db).await;
    db.execute(&format!(
        "UPDATE tasks SET delivery_stage = 'released' WHERE id = '{}'",
        t.id
    ))
    .await;
    db.execute(&format!(
        "INSERT INTO task_stages (task_id, stage, reached_at)
         VALUES ('{}', 'released', '2026-11-28T09:30:00.000000Z')",
        t.id
    ))
    .await;
    assert_eq!(f.task(&t).await.status, TaskStatus::Delivering);
    assert_eq!(f.stage(&t).await, Some(DeliveryStage::Released));
    f.script_list();

    for _ in 0..2 {
        assert_eq!(count(&f.cycle().await, "/releases"), 0);
        let task = f.task(&t).await;
        assert_eq!(task.status, TaskStatus::Done);
        assert_eq!(task.delivery_stage, Some(DeliveryStage::Released));
        assert!(task.done_at.is_some());
        let events = f.store.task_events(t.id).await.unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|e| e.kind == TaskEventKind::Delivered)
                .count(),
            1
        );
    }
}

/// A task the release was already found not to contain is not compared again when the
/// list is read in full for a late one.
#[tokio::test]
async fn a_late_merge_does_not_recheck_tasks_already_checked() {
    let f = fx().await;
    let a = f.merged(12, "a1a1").await;
    let b = f.merged(13, "b2b2").await;
    f.script_list();
    f.release_list(vec![fixtures::release(7, "v2.0.0", false, false)]);
    f.commit("v2.0.0", "f0f0", "2026-11-28T10:59:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 4);
    f.compare("b2b2", "f0f0", "behind", &[], 0);
    f.cycle().await;
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Released));
    assert_eq!(f.stage(&b).await, Some(DeliveryStage::Merged));
    let c = merged_task(&f.state, &f.owner, &f.project, &f.repo, 14).await;
    f.merged.lock().unwrap().push((14, "c3c3".into()));
    f.script_list();
    f.compare("c3c3", "f0f0", "ahead", &[], 2);
    let mut all = Vec::new();
    for _ in 0..3 {
        all.extend(f.cycle().await);
    }
    assert_eq!(f.stage(&c).await, Some(DeliveryStage::Released), "{all:?}");
    assert_eq!(f.stage(&b).await, Some(DeliveryStage::Merged));
    assert_eq!(count(&all, "/compare/b2b2"), 0, "{all:?}");
    assert_eq!(count(&all, "/compare/c3c3...f0f0"), 1, "{all:?}");
}

/// #92 finding: correcting the tag prefix re-reads a list already applied under the old
/// one (the stored ETag would answer `304` and the release would never count).
#[tokio::test]
async fn a_corrected_tag_prefix_reads_the_list_in_full() {
    let f = fx().await;
    f.sources(
        ReleaseSource::GithubReleases,
        Some("api-v*"),
        DeploySource::None,
    )
    .await;
    let a = f.merged(12, "a1a1").await;
    f.script_list();
    f.stub.get(
        &f.p("/releases?per_page=20"),
        vec![
            StubResponse::ok(json!([fixtures::release(7, "web-v2.0.0", false, false)]))
                .etag("\"r1\"")
                .conditional(),
        ],
    );
    f.commit("web-v2.0.0", "f0f0", "2026-11-28T10:59:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 4);
    f.cycle().await;
    assert_eq!(
        f.stage(&a).await,
        Some(DeliveryStage::Merged),
        "the prefix rules it out"
    );
    // Applied for that prefix: read conditionally while nothing changes.
    f.cycle().await;
    let read = f
        .stub
        .requests()
        .into_iter()
        .find(|r| r.path_and_query.ends_with("/releases?per_page=20"))
        .unwrap();
    assert_eq!(read.if_none_match.as_deref(), Some("\"r1\""));
    f.sources(
        ReleaseSource::GithubReleases,
        Some("web-v*"),
        DeploySource::None,
    )
    .await;
    f.cycle().await;
    let read = f
        .stub
        .requests()
        .into_iter()
        .find(|r| r.path_and_query.ends_with("/releases?per_page=20"))
        .unwrap();
    assert_eq!(
        read.if_none_match, None,
        "read in full under the new prefix"
    );
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Released));
}

/// #92 finding: a task released in v1 and waiting for Deployed belongs to v2 too when v2
/// descends from v1, so a generic deploy report naming v2 moves it.
#[tokio::test]
async fn a_later_version_carries_tasks_released_earlier() {
    let f = fx().await;
    f.sources(ReleaseSource::GithubReleases, None, DeploySource::Generic)
        .await;
    let a = f.merged(12, "a1a1").await;
    let b = f.merged(13, "b2b2").await;
    f.script_list();
    f.release_list(vec![fixtures::release(7, "v1.0.0", false, false)]);
    f.commit("v1.0.0", "f0f0", "2026-11-28T10:59:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 4);
    f.compare("b2b2", "f0f0", "behind", &[], 0);
    f.cycle().await;
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Released));
    assert_eq!(f.stage(&b).await, Some(DeliveryStage::Merged));
    f.release_list(vec![
        fixtures::release_at(8, "v2.0.0", "2026-11-28T12:00:00Z"),
        fixtures::release(7, "v1.0.0", false, false),
    ]);
    f.commit("v2.0.0", "e0e0", "2026-11-28T11:59:00Z");
    f.compare("f0f0", "e0e0", "ahead", &["b2b2", "e0e0"], 2);
    f.compare("a1a1", "e0e0", "ahead", &[], 3);
    let paths = f.cycle().await;
    assert_eq!(
        f.stage(&b).await,
        Some(DeliveryStage::Released),
        "{paths:?}"
    );
    let v2 = f.version("v2.0.0").await.unwrap();
    assert!(v2.task_ids.contains(&a.id), "{v2:?}");
    assert!(v2.task_ids.contains(&b.id), "{v2:?}");
    f.state
        .delivery
        .apply_deploy(axle::delivery::signal::DeploySignal {
            project: f.project.id,
            environment: "production".into(),
            version: "v2.0.0".into(),
            sha: None,
            url: None,
            tasks: vec![],
            source: SignalSource::Cli,
            delivery_id: None,
        })
        .await
        .unwrap();
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Deployed));
    assert_eq!(f.stage(&b).await, Some(DeliveryStage::Deployed));
}

/// A release cut from an older line does not contain a task released from main, so its
/// version does not record it.
#[tokio::test]
async fn a_release_that_does_not_contain_a_released_task_does_not_record_it() {
    let f = fx().await;
    f.sources(ReleaseSource::GithubReleases, None, DeploySource::Generic)
        .await;
    let a = f.merged(12, "a1a1").await;
    let b = f.merged(13, "b2b2").await;
    f.script_list();
    f.release_list(vec![fixtures::release(7, "v1.0.0", false, false)]);
    f.commit("v1.0.0", "f0f0", "2026-11-28T10:59:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 4);
    f.compare("b2b2", "f0f0", "behind", &[], 0);
    f.cycle().await;
    f.release_list(vec![
        fixtures::release_at(8, "v0.9.1", "2026-11-28T12:00:00Z"),
        fixtures::release(7, "v1.0.0", false, false),
    ]);
    f.commit("v0.9.1", "e0e0", "2026-11-28T11:59:00Z");
    f.compare("f0f0", "e0e0", "diverged", &["e0e0"], 1);
    f.compare("b2b2", "e0e0", "ahead", &[], 1);
    // A is checked on its own and v0.9.1 does not contain it.
    f.compare("a1a1", "e0e0", "behind", &[], 0);
    f.cycle().await;
    assert_eq!(f.stage(&b).await, Some(DeliveryStage::Released));
    let v = f.version("v0.9.1").await.unwrap();
    assert_eq!(v.task_ids, vec![b.id]);
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Released));
}

/// Codex P2 (round 3): with a cap of 2, an older deployment pending forever took the one
/// status read left every cycle, so a newer successful one was never read. Status reads
/// now go on after the deployment last read still pending.
#[tokio::test]
async fn a_deployment_pending_forever_does_not_block_newer_ones() {
    let f = fx_key(
        "github.com/acme/web",
        &[("AXL_GITHUB_MAX_REQUESTS_PER_CYCLE", "2")],
        None,
    )
    .await;
    f.deploy_fx().await;
    let a = f.merged(12, "a1a1").await;
    f.script_list();
    f.deployments(vec![
        fixtures::deployment(6, "f0f0", "main", "production"),
        fixtures::deployment(5, "eeee", "main", "production"),
    ]);
    f.statuses(5, &["in_progress"]);
    f.statuses(6, &["success"]);
    f.compare("a1a1", "f0f0", "ahead", &[], 2);
    let mut all = Vec::new();
    for _ in 0..12 {
        all.extend(f.cycle().await);
        if f.stage(&a).await == Some(DeliveryStage::Deployed) {
            break;
        }
    }
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Deployed), "{all:?}");
    assert!(count(&all, "/deployments/6/statuses") >= 1, "{all:?}");
}

/// Codex P2 (round 4): v1 and v2 first processed in the same cycle, v2 descending from v1.
/// The task v1 just released must be carried into v2, so a deploy naming only v2 moves it.
#[tokio::test]
async fn releases_in_one_cycle_carry_what_the_earlier_one_released() {
    let f = fx().await;
    f.sources(ReleaseSource::GithubReleases, None, DeploySource::Generic)
        .await;
    let a = f.merged(12, "a1a1").await;
    let b = f.merged(13, "b2b2").await;
    f.script_list();
    f.release_list(vec![
        fixtures::release_at(8, "v2.0.0", "2026-11-28T12:00:00Z"),
        fixtures::release(7, "v1.0.0", false, false),
    ]);
    f.commit("v1.0.0", "f0f0", "2026-11-28T10:59:00Z");
    f.commit("v2.0.0", "e0e0", "2026-11-28T11:59:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 4);
    f.compare("b2b2", "f0f0", "behind", &[], 0);
    f.compare("f0f0", "e0e0", "ahead", &["b2b2", "e0e0"], 2);
    f.compare("a1a1", "e0e0", "ahead", &[], 3);
    let paths = f.cycle().await;
    assert_eq!(
        f.stage(&a).await,
        Some(DeliveryStage::Released),
        "{paths:?}"
    );
    assert_eq!(
        f.stage(&b).await,
        Some(DeliveryStage::Released),
        "{paths:?}"
    );
    let v2 = f.version("v2.0.0").await.unwrap();
    assert!(v2.task_ids.contains(&a.id), "{v2:?}");
    assert!(v2.task_ids.contains(&b.id), "{v2:?}");
    f.state
        .delivery
        .apply_deploy(axle::delivery::signal::DeploySignal {
            project: f.project.id,
            environment: "production".into(),
            version: "v2.0.0".into(),
            sha: None,
            url: None,
            tasks: vec![],
            source: SignalSource::Cli,
            delivery_id: None,
        })
        .await
        .unwrap();
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Deployed));
    assert_eq!(f.stage(&b).await, Some(DeliveryStage::Deployed));
}

/// Codex P2 (round 5): v1 contains every waiting task, so nothing waits when v2 (which
/// descends from v1) is processed in the same cycle. v2 must still check its ancestry and
/// carry v1's tasks, so a deploy naming only v2 moves them.
#[tokio::test]
async fn a_release_with_nothing_left_waiting_still_carries_the_previous_one() {
    let f = fx().await;
    f.sources(ReleaseSource::GithubReleases, None, DeploySource::Generic)
        .await;
    let a = f.merged(12, "a1a1").await;
    let b = f.merged(13, "b2b2").await;
    f.script_list();
    f.release_list(vec![
        fixtures::release_at(8, "v2.0.0", "2026-11-28T12:00:00Z"),
        fixtures::release(7, "v1.0.0", false, false),
    ]);
    f.commit("v1.0.0", "f0f0", "2026-11-28T10:59:00Z");
    f.commit("v2.0.0", "e0e0", "2026-11-28T11:59:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 4);
    f.compare("b2b2", "f0f0", "ahead", &[], 3);
    f.compare("f0f0", "e0e0", "ahead", &["e0e0"], 1);
    f.compare("a1a1", "e0e0", "ahead", &[], 3);
    f.compare("b2b2", "e0e0", "ahead", &[], 2);
    let paths = f.cycle().await;
    assert_eq!(
        f.stage(&a).await,
        Some(DeliveryStage::Released),
        "{paths:?}"
    );
    assert_eq!(
        f.stage(&b).await,
        Some(DeliveryStage::Released),
        "{paths:?}"
    );
    let v2 = f.version("v2.0.0").await.unwrap();
    assert!(
        v2.task_ids.contains(&a.id) && v2.task_ids.contains(&b.id),
        "{v2:?}"
    );
    f.state
        .delivery
        .apply_deploy(axle::delivery::signal::DeploySignal {
            project: f.project.id,
            environment: "production".into(),
            version: "v2.0.0".into(),
            sha: None,
            url: None,
            tasks: vec![],
            source: SignalSource::Cli,
            delivery_id: None,
        })
        .await
        .unwrap();
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Deployed));
    assert_eq!(f.stage(&b).await, Some(DeliveryStage::Deployed));
}

/// The same with tags: the newer tag carries the older one's tasks.
#[tokio::test]
async fn a_tag_with_nothing_left_waiting_still_carries_the_previous_one() {
    let f = fx().await;
    f.sources(ReleaseSource::GithubTags, Some("v*"), DeploySource::Generic)
        .await;
    let a = f.merged(12, "a1a1").await;
    f.script_list();
    f.stub.get(
        &f.p("/tags?per_page=50"),
        vec![StubResponse::ok(json!([
            fixtures::tag("v2.0.0", "e0e0"),
            fixtures::tag("v1.0.0", "f0f0"),
        ]))],
    );
    f.commit("f0f0", "f0f0", "2026-11-28T10:30:00Z");
    f.commit("e0e0", "e0e0", "2026-11-28T11:30:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 2);
    f.compare("f0f0", "e0e0", "ahead", &["e0e0"], 1);
    f.compare("a1a1", "e0e0", "ahead", &[], 3);
    let paths = f.cycle().await;
    assert_eq!(
        f.stage(&a).await,
        Some(DeliveryStage::Released),
        "{paths:?}"
    );
    let v2 = f.version("v2.0.0").await.unwrap();
    assert!(v2.task_ids.contains(&a.id), "{v2:?} {paths:?}");
}

/// Codex P2 (on 7a418a1): v1 releases a project's last merged task; v2, descending from
/// v1, arrives in a later cycle with nothing waiting for Released. v2 is still read,
/// recorded and carries v1's task, so a deploy naming only v2 moves it.
#[tokio::test]
async fn a_later_release_with_nothing_waiting_still_carries_released_tasks() {
    let f = fx().await;
    f.sources(ReleaseSource::GithubReleases, None, DeploySource::Generic)
        .await;
    let a = f.merged(12, "a1a1").await;
    f.script_list();
    f.release_list(vec![fixtures::release(7, "v1.0.0", false, false)]);
    f.commit("v1.0.0", "f0f0", "2026-11-28T10:59:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 4);
    f.cycle().await;
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Released));
    f.release_list(vec![
        fixtures::release_at(8, "v2.0.0", "2026-11-28T12:00:00Z"),
        fixtures::release(7, "v1.0.0", false, false),
    ]);
    f.commit("v2.0.0", "e0e0", "2026-11-28T11:59:00Z");
    f.compare("f0f0", "e0e0", "ahead", &["e0e0"], 1);
    f.compare("a1a1", "e0e0", "ahead", &[], 3);
    let paths = f.cycle().await;
    let v2 = f.version("v2.0.0").await;
    assert!(
        v2.as_ref().is_some_and(|v| v.task_ids.contains(&a.id)),
        "{v2:?} {paths:?}"
    );
    f.state
        .delivery
        .apply_deploy(axle::delivery::signal::DeploySignal {
            project: f.project.id,
            environment: "production".into(),
            version: "v2.0.0".into(),
            sha: None,
            url: None,
            tasks: vec![],
            source: SignalSource::Cli,
            delivery_id: None,
        })
        .await
        .unwrap();
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Deployed));
    // Settled: the next cycles read the list (conditionally) and nothing else.
    let paths = f.cycle().await;
    assert_eq!(count(&paths, "/compare/"), 0, "{paths:?}");
    assert_eq!(count(&paths, "/commits/"), 0, "{paths:?}");
}

/// The same when the cap defers v2 to the next cycle after v1 moved every waiting task.
#[tokio::test]
async fn a_release_deferred_after_the_last_task_moved_still_carries_it() {
    let f = fx_key(
        "github.com/acme/web",
        &[("AXL_GITHUB_MAX_REQUESTS_PER_CYCLE", "4")],
        None,
    )
    .await;
    f.sources(ReleaseSource::GithubReleases, None, DeploySource::Generic)
        .await;
    let a = f.merged(12, "a1a1").await;
    f.script_list();
    f.release_list(vec![
        fixtures::release_at(8, "v2.0.0", "2026-11-28T12:00:00Z"),
        fixtures::release(7, "v1.0.0", false, false),
    ]);
    f.commit("v1.0.0", "f0f0", "2026-11-28T10:59:00Z");
    f.commit("v2.0.0", "e0e0", "2026-11-28T11:59:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 4);
    f.compare("f0f0", "e0e0", "ahead", &["e0e0"], 1);
    f.compare("a1a1", "e0e0", "ahead", &[], 3);
    let mut all = Vec::new();
    for _ in 0..8 {
        all.extend(f.cycle().await);
        if f.version("v2.0.0")
            .await
            .is_some_and(|v| v.task_ids.contains(&a.id))
        {
            break;
        }
    }
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Released), "{all:?}");
    let v2 = f.version("v2.0.0").await;
    assert!(
        v2.as_ref().is_some_and(|v| v.task_ids.contains(&a.id)),
        "{v2:?} {all:?}"
    );
}

/// Codex P2 (on 7a418a1): with a cap of 2, an older release whose tag commit GitHub does
/// not know took the one read left every cycle; it is passed over once seen missing.
#[tokio::test]
async fn a_release_with_a_missing_tag_does_not_block_newer_ones() {
    let f = fx_key(
        "github.com/acme/web",
        &[("AXL_GITHUB_MAX_REQUESTS_PER_CYCLE", "2")],
        None,
    )
    .await;
    let a = f.merged(12, "a1a1").await;
    f.script_list();
    f.release_list(vec![
        fixtures::release_at(8, "v2.0.0", "2026-11-28T12:00:00Z"),
        fixtures::release(7, "v1.0.0-gone", false, false),
    ]);
    // `/commits/v1.0.0-gone` is not scripted: the stub answers 404.
    f.commit("v2.0.0", "e0e0", "2026-11-28T11:59:00Z");
    f.compare("a1a1", "e0e0", "ahead", &[], 2);
    let mut all = Vec::new();
    for _ in 0..12 {
        all.extend(f.cycle().await);
        if f.stage(&a).await == Some(DeliveryStage::Released) {
            break;
        }
    }
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Released), "{all:?}");
    assert_eq!(count(&all, "/commits/v1.0.0-gone"), 1, "{all:?}");
}

// ---- Released tasks against every new release (no carry-over chain) -----------------------

async fn deploy_named(f: &Fx, version: &str) {
    f.state
        .delivery
        .apply_deploy(axle::delivery::signal::DeploySignal {
            project: f.project.id,
            environment: "production".into(),
            version: version.into(),
            sha: None,
            url: None,
            tasks: vec![],
            source: SignalSource::Cli,
            delivery_id: None,
        })
        .await
        .unwrap();
}

/// Path A: a hotfix release from an older line lands between v1 and v2. v2 does not descend
/// from the hotfix, but it contains v1's task, so its version records it.
#[tokio::test]
async fn a_hotfix_release_in_between_does_not_hide_released_tasks() {
    let f = fx().await;
    f.sources(ReleaseSource::GithubReleases, None, DeploySource::Generic)
        .await;
    let a = f.merged(12, "a1a1").await;
    f.script_list();
    f.release_list(vec![fixtures::release(7, "v1.0.0", false, false)]);
    f.commit("v1.0.0", "f0f0", "2026-11-28T10:59:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 4);
    f.cycle().await;
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Released));
    // A hotfix cut from an older tag: it does not contain A.
    f.release_list(vec![
        fixtures::release_at(9, "v0.9.1", "2026-11-28T11:30:00Z"),
        fixtures::release(7, "v1.0.0", false, false),
    ]);
    f.commit("v0.9.1", "d0d0", "2026-11-28T11:29:00Z");
    f.compare("f0f0", "d0d0", "diverged", &["d0d0"], 1);
    f.compare("a1a1", "d0d0", "behind", &[], 0);
    f.cycle().await;
    assert!(f.version("v0.9.1").await.unwrap().task_ids.is_empty());
    // v2 from main: the hotfix is its "previous" release, but v2 does not descend from it.
    f.release_list(vec![
        fixtures::release_at(10, "v2.0.0", "2026-11-28T12:00:00Z"),
        fixtures::release_at(9, "v0.9.1", "2026-11-28T11:30:00Z"),
        fixtures::release(7, "v1.0.0", false, false),
    ]);
    f.commit("v2.0.0", "e0e0", "2026-11-28T11:59:00Z");
    f.compare("d0d0", "e0e0", "diverged", &["e0e0"], 1);
    f.compare("a1a1", "e0e0", "ahead", &[], 5);
    let paths = f.cycle().await;
    let v2 = f.version("v2.0.0").await.unwrap();
    assert!(v2.task_ids.contains(&a.id), "{v2:?} {paths:?}");
    deploy_named(&f, "v2.0.0").await;
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Deployed));
}

/// Path B (Codex round 6): v1 and v2 (which descends from v1) are both settled when Axle
/// records task B's merge. B is reconciled into v1, and v2 must record it too, so a deploy
/// naming only v2 moves it.
#[tokio::test]
async fn a_late_merge_reconciled_into_an_older_release_reaches_newer_ones() {
    let f = fx().await;
    f.sources(ReleaseSource::GithubReleases, None, DeploySource::Generic)
        .await;
    let a = f.merged(12, "a1a1").await;
    f.script_list();
    f.release_list(vec![
        fixtures::release_at(8, "v2.0.0", "2026-11-28T12:00:00Z"),
        fixtures::release(7, "v1.0.0", false, false),
    ]);
    f.commit("v1.0.0", "f0f0", "2026-11-28T10:59:00Z");
    f.commit("v2.0.0", "e0e0", "2026-11-28T11:59:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 4);
    f.compare("f0f0", "e0e0", "ahead", &["e0e0"], 1);
    f.compare("a1a1", "e0e0", "ahead", &[], 5);
    f.cycle().await;
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Released));
    assert!(f.version("v2.0.0").await.unwrap().task_ids.contains(&a.id));
    // B merged before both releases, but Axle records its merge only now.
    let b = merged_task(&f.state, &f.owner, &f.project, &f.repo, 13).await;
    f.merged.lock().unwrap().push((13, "b2b2".into()));
    f.script_list();
    f.compare("b2b2", "f0f0", "ahead", &[], 3);
    f.compare("b2b2", "e0e0", "ahead", &[], 4);
    let mut all = Vec::new();
    for _ in 0..4 {
        all.extend(f.cycle().await);
    }
    assert_eq!(f.stage(&b).await, Some(DeliveryStage::Released), "{all:?}");
    let v2 = f.version("v2.0.0").await.unwrap();
    assert!(v2.task_ids.contains(&b.id), "{v2:?} {all:?}");
    deploy_named(&f, "v2.0.0").await;
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Deployed));
    assert_eq!(f.stage(&b).await, Some(DeliveryStage::Deployed));
    // Settled: nothing is compared again.
    let paths = f.cycle().await;
    assert_eq!(count(&paths, "/compare/"), 0, "{paths:?}");
}

/// Path C: a task released by a generic report (a version without a commit) is recorded by
/// the next GitHub release that contains it.
#[tokio::test]
async fn a_task_released_by_a_generic_report_joins_the_next_github_release() {
    let f = fx().await;
    f.sources(ReleaseSource::GithubReleases, None, DeploySource::Generic)
        .await;
    let a = f.merged(12, "a1a1").await;
    f.state
        .delivery
        .apply_release(axle::delivery::signal::ReleaseSignal {
            project: f.project.id,
            version: "build-77".into(),
            sha: None,
            url: None,
            tasks: vec![axle::delivery::signal::TaskRef::Id(a.id)],
            merge_shas: vec![],
            source: SignalSource::Cli,
            delivery_id: None,
        })
        .await
        .unwrap();
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Released));
    f.script_list();
    f.release_list(vec![fixtures::release_at(
        8,
        "v2.0.0",
        "2026-11-28T12:00:00Z",
    )]);
    f.commit("v2.0.0", "e0e0", "2026-11-28T11:59:00Z");
    f.compare("a1a1", "e0e0", "ahead", &[], 3);
    let paths = f.cycle().await;
    let v2 = f.version("v2.0.0").await;
    assert!(
        v2.as_ref().is_some_and(|v| v.task_ids.contains(&a.id)),
        "{v2:?} {paths:?}"
    );
    deploy_named(&f, "v2.0.0").await;
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Deployed));
}

/// Checking released tasks against new releases stays under the cap and is retried, never
/// settled unfinished: with a cap of 2, v2 records A only once its own compare went out.
#[tokio::test]
async fn released_task_checks_are_retried_under_a_low_cap() {
    let f = fx_key(
        "github.com/acme/web",
        &[("AXL_GITHUB_MAX_REQUESTS_PER_CYCLE", "2")],
        None,
    )
    .await;
    f.sources(ReleaseSource::GithubReleases, None, DeploySource::Generic)
        .await;
    let a = f.merged(12, "a1a1").await;
    f.script_list();
    f.release_list(vec![fixtures::release(7, "v1.0.0", false, false)]);
    f.commit("v1.0.0", "f0f0", "2026-11-28T10:59:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 4);
    for _ in 0..8 {
        f.cycle().await;
        if f.stage(&a).await == Some(DeliveryStage::Released) {
            break;
        }
    }
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Released));
    f.release_list(vec![
        fixtures::release_at(8, "v2.0.0", "2026-11-28T12:00:00Z"),
        fixtures::release(7, "v1.0.0", false, false),
    ]);
    f.commit("v2.0.0", "e0e0", "2026-11-28T11:59:00Z");
    let listed: Vec<String> = (0..250).map(|i| format!("{i:040x}")).collect();
    let refs: Vec<&str> = listed.iter().map(String::as_str).collect();
    f.compare("f0f0", "e0e0", "ahead", &refs, 400);
    f.compare("a1a1", "e0e0", "ahead", &[], 9);
    let mut all = Vec::new();
    for _ in 0..12 {
        let report_paths = f.cycle().await;
        all.extend(report_paths);
        if f.signals()
            .await
            .iter()
            .any(|s| s.delivery_id.as_deref() == Some("github:release:8"))
        {
            break;
        }
    }
    let v2 = f.version("v2.0.0").await.unwrap();
    assert!(
        v2.task_ids.contains(&a.id),
        "settled only with A recorded: {v2:?} {all:?}"
    );
    assert_eq!(count(&all, "/compare/a1a1...e0e0"), 1, "{all:?}");
}

/// Path D: a release whose compares the cap deferred is finished even after it drops off the
/// 20-entry release list.
#[tokio::test]
async fn a_deferred_release_is_finished_after_it_drops_off_the_list() {
    let f = fx_key(
        "github.com/acme/web",
        &[("AXL_GITHUB_MAX_REQUESTS_PER_CYCLE", "2")],
        None,
    )
    .await;
    let a = f.merged(12, "a1a1").await;
    f.script_list();
    f.release_list(vec![fixtures::release(7, "v1.0.0", false, false)]);
    f.commit("v1.0.0", "f0f0", "2026-11-28T10:59:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 4);
    // Cycles until the release list and v1's tag commit were read (no room for the compare).
    let mut all = Vec::new();
    for _ in 0..6 {
        all.extend(f.cycle().await);
        if count(&all, "/commits/v1.0.0") == 1 {
            break;
        }
    }
    assert_eq!(count(&all, "/commits/v1.0.0"), 1, "{all:?}");
    assert_eq!(count(&all, "/compare/"), 0, "{all:?}");
    // Twenty newer drafts push v1 off the list.
    let drafts: Vec<serde_json::Value> = (100..120)
        .map(|i| fixtures::release(i, &format!("v9.{i}.0"), true, false))
        .collect();
    f.release_list(drafts);
    for _ in 0..6 {
        all.extend(f.cycle().await);
        if f.stage(&a).await == Some(DeliveryStage::Released) {
            break;
        }
    }
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Released), "{all:?}");
    let s = f.signals().await;
    assert_eq!(s[0].delivery_id.as_deref(), Some("github:release:7"));
}

/// Codex P2 (round 7): a task that reaches Released outside the poller (a generic report)
/// while the release list is unchanged must still be checked against the releases already
/// applied; the list's applied state names the released tasks, so it is read in full.
#[tokio::test]
async fn a_task_released_elsewhere_is_checked_against_applied_releases() {
    let f = fx_key(
        "github.com/acme/web",
        &[("AXL_GITHUB_MAX_REQUESTS_PER_CYCLE", "2")],
        None,
    )
    .await;
    f.sources(ReleaseSource::GithubReleases, None, DeploySource::Generic)
        .await;
    let a = f.merged(12, "a1a1").await;
    f.script_list();
    f.stub.get(
        &f.p("/releases?per_page=20"),
        vec![
            StubResponse::ok(json!([fixtures::release(7, "v1.0.0", false, false)]))
                .etag("\"r1\"")
                .conditional(),
        ],
    );
    f.commit("v1.0.0", "f0f0", "2026-11-28T10:59:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 4);
    f.compare("b2b2", "f0f0", "ahead", &[], 3);
    for _ in 0..8 {
        f.cycle().await;
        if f.stage(&a).await == Some(DeliveryStage::Released) {
            break;
        }
    }
    assert_eq!(f.stage(&a).await, Some(DeliveryStage::Released));
    // B's merge is read in a cycle whose cap leaves no room for the release list; before
    // the list is read again, a generic report releases B.
    let b = merged_task(&f.state, &f.owner, &f.project, &f.repo, 13).await;
    f.merged.lock().unwrap().push((13, "b2b2".into()));
    f.script_list();
    let mut set_up = false;
    for _ in 0..8 {
        let paths = f.cycle().await;
        if f.stage(&b).await == Some(DeliveryStage::Merged) {
            assert_eq!(count(&paths, "/releases"), 0, "{paths:?}");
            f.state
                .delivery
                .apply_release(axle::delivery::signal::ReleaseSignal {
                    project: f.project.id,
                    version: "build-2".into(),
                    sha: None,
                    url: None,
                    tasks: vec![axle::delivery::signal::TaskRef::Id(b.id)],
                    merge_shas: vec![],
                    source: SignalSource::Cli,
                    delivery_id: None,
                })
                .await
                .unwrap();
            set_up = true;
            break;
        }
    }
    assert!(set_up, "B's merge was never read on its own");
    assert_eq!(f.stage(&b).await, Some(DeliveryStage::Released));
    let mut all = Vec::new();
    for _ in 0..8 {
        all.extend(f.cycle().await);
        if f.version("v1.0.0")
            .await
            .is_some_and(|v| v.task_ids.contains(&b.id))
        {
            break;
        }
    }
    let v1 = f.version("v1.0.0").await.unwrap();
    assert!(v1.task_ids.contains(&b.id), "{v1:?} {all:?}");
    deploy_named(&f, "v1.0.0").await;
    assert_eq!(f.stage(&b).await, Some(DeliveryStage::Deployed));
}

/// A task's PR #12 merges into the default branch (its Merged stage records that merge
/// commit); its PR #14 merges later into another branch. The release wait follows the merge
/// the Merged stage recorded, not the later one, which no release of `main` contains.
#[tokio::test]
async fn release_follows_the_merge_into_the_default_branch() {
    let f = fx().await;
    let t = f
        .state
        .tasks
        .create(
            Caller::Agent(&f.owner),
            NewTask {
                project_id: f.project.id,
                title: "two PRs".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    f.state.tasks.claim(&f.owner, t.id).await.unwrap();
    for n in [12, 14] {
        f.state
            .delivery
            .link_pr(
                Caller::Agent(&f.owner),
                t.id,
                &format!("https://github.com/{}/pull/{n}", f.repo),
            )
            .await
            .unwrap();
    }
    f.state
        .tasks
        .complete(
            &f.owner,
            t.id,
            Completion {
                summary: "shipped".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    let main = merged_pull(&f.repo, 12, "a1a1");
    let mut side = merged_pull(&f.repo, 14, "c3c3");
    side["base"]["ref"] = json!("feat/side");
    side["merged_at"] = json!("2026-11-28T10:30:00Z");
    for (n, body) in [(12, &main), (14, &side)] {
        f.stub.get(
            &f.p(&format!("/pulls/{n}")),
            vec![StubResponse::ok(body.clone())],
        );
    }
    f.stub.get(
        &list_path(&f.repo),
        vec![StubResponse::ok(json!([side.clone(), main.clone()]))],
    );
    f.cycle().await;
    assert_eq!(f.stage(&t).await, Some(DeliveryStage::Merged));

    f.release_list(vec![fixtures::release(7, "v2.0.0", false, false)]);
    f.commit("v2.0.0", "f0f0", "2026-11-28T10:59:00Z");
    f.compare("a1a1", "f0f0", "ahead", &[], 4);
    f.compare("c3c3", "f0f0", "diverged", &[], 2);
    let paths = f.cycle().await;
    assert_eq!(
        f.stage(&t).await,
        Some(DeliveryStage::Released),
        "{paths:?}"
    );
    assert_eq!(count(&paths, "/compare/c3c3"), 0, "{paths:?}");
}
