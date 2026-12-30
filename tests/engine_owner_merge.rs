//! The owner's merge request (`delivery::engine::owner_merge`, `service::delivery::owner_merge`)
//! carried out by auto-merge's rule in live rule passes against the scripted GitHub stub,
//! with `delivery.auto_merge` off: only the PRs that were ready when the owner pressed are
//! merged, bottom first, and a push beyond a PR's changes (or a removal from the merge
//! queue) stops the run.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::delivery::engine::log::LogSink;
use axle::delivery::engine::model::{
    Access, ChangedFile, CheckRollup, CrState, Person, PrSnapshot, Review, Verdict,
};
use axle::delivery::engine::perform::ServicePerformer;
use axle::delivery::engine::registry::ActionHandlers;
use axle::delivery::engine::review::Codex;
use axle::delivery::engine::rules::RulePass;
use axle::delivery::followups::{MergedByKind, RevertMarks};
use axle::delivery::github::credentials::ByPurpose;
use axle::domain::{DeliveryStage, PrState, ProjectId, SessionId, TaskEventKind, TaskId};
use axle::http::AppState;
use axle::service::delivery::owner_merge::{MergeState, MergeStatus};
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::tasks::{Caller, Completion, NewTask};
use axle::settings::SettingScope;
use axle::store::{DeliveryMergeWrite, SnapshotWrite, Store};
use common::github_stub::{GithubStub, RecordedRequest, StubResponse};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::macros::datetime;

const T0: OffsetDateTime = datetime!(2026-12-29 9:00 UTC);

fn sha(c: char) -> String {
    c.to_string().repeat(40)
}

struct Fx {
    clock: Arc<TestClock>,
    stub: GithubStub,
    state: AppState,
    project: ProjectId,
    tasks: Vec<TaskId>,
}

/// One PR: number, head branch, base branch, head.
type Pr = (i64, String, String, String);

/// A stack of `n` PRs (`f1` on `main`, `f2` on `f1`, …), one delivering task each, heads
/// `a`, `b`, … ; auto-merge off, merging from the app on, low risk under `docs/**`.
async fn fx(store: Arc<dyn Store>, n: i64) -> (Fx, Vec<Pr>) {
    let prs: Vec<Pr> = (1..=n)
        .map(|i| {
            (
                i,
                format!("f{i}"),
                if i == 1 {
                    "main".into()
                } else {
                    format!("f{}", i - 1)
                },
                sha((b'a' + (i - 1) as u8) as char),
            )
        })
        .collect();
    let stub = GithubStub::start().await;
    let clock = Arc::new(TestClock::new(T0));
    let url = stub.url.clone();
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        "AXL_GITHUB_TOKEN" => Some("r0k".into()),
        "AXL_GITHUB_MERGE_TOKEN" => Some("w0k".into()),
        "AXL_GITHUB_API_URL" => Some(url.clone()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store, clock.clone(), config);
    let (tok, _) = state.auth.create("test").await.unwrap();
    let owner = IdentityService::resolve(
        &*state.store,
        &*clock,
        IdentityInput {
            project_key: Some("github.com/acme/web".into()),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: tok,
            folder: None,
        },
    )
    .await
    .unwrap();
    let project = owner.project.clone().unwrap();
    state
        .delivery
        .set_stages(&project, vec![DeliveryStage::InPr, DeliveryStage::Merged])
        .await
        .unwrap();
    let mut tasks = Vec::new();
    for (n, head_ref, base_ref, head) in &prs {
        let t = state
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: project.id,
                    title: format!("t{n}"),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        state.tasks.claim(&owner, t.id).await.unwrap();
        state
            .delivery
            .link_pr(
                Caller::Human,
                t.id,
                &format!("https://github.com/acme/web/pull/{n}"),
            )
            .await
            .unwrap();
        state
            .tasks
            .complete(&owner, t.id, Completion::default())
            .await
            .unwrap();
        row(&state, *n, head_ref, base_ref, head, PrState::Open).await;
        tasks.push(t.id);
    }
    let f = Fx {
        clock,
        stub,
        state,
        project: project.id,
        tasks,
    };
    let scope = SettingScope::Project(f.project);
    f.set(scope, "delivery.allow_ui_merge", json!(true)).await;
    f.set(
        scope,
        "delivery.auto_merge_tiers",
        json!({"high": ["src/store/**"], "low": ["docs/**"], "default": "high"}),
    )
    .await;
    for (n, h, b, head) in &prs {
        f.store_snap(&snap(*n, h, b, head)).await;
    }
    (f, prs)
}

/// Axle's row of PR `n`.
async fn row(state: &AppState, n: i64, head_ref: &str, base_ref: &str, head: &str, st: PrState) {
    state
        .store
        .update_pr_snapshot(
            &axle::store::PrSnapshot {
                repo: "acme/web".into(),
                number: n,
                state: st,
                title: format!("PR {n}"),
                head_ref: head_ref.into(),
                head_sha: head.into(),
                base_ref: base_ref.into(),
                default_branch: Some("main".into()),
                merged_at: None,
                merge_commit_sha: None,
                mergeable: Some("clean".into()),
                opened_at: None,
            },
            state.clock.now(),
        )
        .await
        .unwrap();
}

/// The engine's snapshot of PR `n`: open, CI passing, one low-risk file, a clean Codex review
/// on its head.
fn snap(n: i64, source: &str, target: &str, head: &str) -> PrSnapshot {
    let mut s: PrSnapshot = serde_json::from_value(json!({
        "repo": {"forge": "github", "host": "github.com", "path": "acme/web"},
        "change": {
            "number": n, "state": "open", "draft": false, "title": "t",
            "author": {"login": "octo", "bot": false},
            "source_branch": source, "target_branch": target, "default_branch": "main",
            "head_sha": head, "base_sha": "base", "mergeable": true,
            "merge_state": "clean", "commits": [], "commits_complete": true, "files": [],
            "files_complete": true, "patch_hash": null, "merge_commit_sha": null,
            "merged_at": null, "merge_method": null
        },
        "checks": {"rollup": "passing", "complete": true, "items": []},
        "reviews": {"items": [], "complete": true},
        "threads": {"items": [], "complete": true},
        "conversation": {"comments": [], "complete": true},
        "taken_at": "2026-12-29T09:00:00Z",
        "observed_with": "env:AXL_GITHUB_TOKEN"
    }))
    .unwrap();
    s.change.files = vec![file("docs/guide.md", 10)];
    s.reviews.items.push(Review {
        id: None,
        reviewer: Person {
            login: "chatgpt-codex-connector[bot]".into(),
            bot: true,
        },
        access: Access::None,
        verdict: Verdict::Commented,
        head_sha: Some(head.into()),
        submitted_at: Some(T0),
        comments: Some(0),
    });
    s
}

fn file(path: &str, additions: i64) -> ChangedFile {
    ChangedFile {
        path: path.into(),
        additions,
        deletions: 0,
        change: "modified".into(),
        previous_path: None,
    }
}

impl Fx {
    async fn store_snap(&self, s: &PrSnapshot) {
        // Under the host the delivery service keys PRs by (the stub's).
        let mut s = s.clone();
        s.repo.host = self.host();
        let s = &s;
        let k = s.key();
        let json = s.to_json();
        self.state
            .store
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
                taken_at: self.state.clock.now(),
            })
            .await
            .unwrap();
    }

    fn host(&self) -> String {
        axle::delivery::engine::github::github_host(&self.state.config.github.api_url)
    }

    async fn set(&self, scope: SettingScope, key: &str, v: Value) {
        axle::service::settings::set(&*self.state.store, self.state.clock.now(), scope, key, &v)
            .await
            .unwrap();
    }

    /// One live rule pass a minute after the last.
    async fn pass(&self) {
        self.clock.advance(time::Duration::minutes(1));
        let providers = self.state.github.clone().expect("a GitHub credential");
        let performer = Arc::new(ServicePerformer::new(
            self.state.delivery.clone(),
            self.state.merger.clone(),
            Arc::new(ActionHandlers::new()),
        ));
        let log: LogSink = Arc::new(|_| {});
        RulePass::new(
            self.state.store.clone(),
            self.state.clock.clone(),
            self.host(),
            Some(Arc::new(ByPurpose(providers))),
            Arc::new(Codex),
            log,
        )
        .with_live(performer)
        .run()
        .await;
    }

    /// GitHub's live PR `n` at `head` on `base`, its repository's merge methods, and a merge
    /// that lands.
    fn mergeable(&self, n: i64, head: &str, base: &str) {
        self.stub.get(
            &format!("/repos/acme/web/pulls/{n}"),
            vec![StubResponse::ok(json!({
                "number": n, "state": "open", "title": "Change",
                "html_url": format!("https://github.com/acme/web/pull/{n}"),
                "merged_at": null, "merge_commit_sha": null,
                "head": { "ref": format!("f{n}"), "sha": head },
                "base": { "ref": base, "repo": { "default_branch": "main" } },
                "mergeable": true, "mergeable_state": "clean", "draft": false,
                "node_id": format!("PR_kwDOacme{n}"),
            }))],
        );
        self.stub.get(
            "/repos/acme/web",
            vec![StubResponse::ok(json!({
                "allow_merge_commit": true, "allow_squash_merge": true, "allow_rebase_merge": false
            }))],
        );
        self.stub.on(
            "POST",
            &format!("/repos/acme/web/issues/{n}/comments"),
            vec![StubResponse::json(201, json!({ "id": n }))],
        );
        self.stub.on(
            "PUT",
            &format!("/repos/acme/web/pulls/{n}/merge-async"),
            vec![StubResponse::ok(
                json!({ "status": "merged", "details": { "sha": "c".repeat(40) } }),
            )],
        );
    }

    /// The merge requests sent, as `(number, pinned head)`.
    fn merges(&self) -> Vec<(i64, String)> {
        self.stub
            .requests()
            .into_iter()
            .filter(|r: &RecordedRequest| r.method == "PUT")
            .map(|r| {
                let n: i64 = r
                    .path_and_query
                    .trim_start_matches("/repos/acme/web/pulls/")
                    .trim_end_matches("/merge-async")
                    .parse()
                    .unwrap();
                let body: Value = serde_json::from_str(&r.body).unwrap();
                (n, body["sha"].as_str().unwrap_or_default().to_string())
            })
            .collect()
    }

    /// PR `n` merged (as the observer reads it), and the PR above it retargeted to `main`.
    async fn landed(&self, prs: &[Pr], n: i64) {
        let (_, h, b, head) = &prs[(n - 1) as usize];
        let mut s = snap(n, h, b, head);
        s.change.state = CrState::Merged;
        self.store_snap(&s).await;
        row(&self.state, n, h, b, head, PrState::Merged).await;
        if let Some((m, h, _, head)) = prs.get(n as usize) {
            self.store_snap(&snap(*m, h, "main", head)).await;
            row(&self.state, *m, h, "main", head, PrState::Open).await;
        }
    }

    async fn status(&self, task: usize) -> MergeStatus {
        self.state
            .delivery
            .merge_status(self.state.merger.as_deref(), self.tasks[task])
            .await
            .unwrap()
            .expect("a merge status")
    }

    async fn press(&self, task: usize, intent: &str) -> MergeStatus {
        let s = self.status(task).await;
        self.state
            .delivery
            .start_owner_merge(
                self.state.merger.as_deref(),
                self.tasks[task],
                &s.fingerprint,
                true,
                intent,
                None,
            )
            .await
            .unwrap()
    }
}

store_matrix!(
    runs_only_the_pressed_prefix,
    |store: Arc<dyn Store>| async move {
        let (f, prs) = fx(store, 4).await;
        // #3's CI fails: the ready run is #1-#2.
        let mut s3 = snap(3, "f3", "f2", &prs[2].3);
        s3.checks.rollup = CheckRollup::Failing;
        f.store_snap(&s3).await;
        let s = f.status(0).await;
        assert_eq!((s.state, s.ready, s.prs.len()), (MergeState::Ready, 2, 4));
        assert_eq!(s.holding().as_deref(), Some("PR #3: CI is failing"));
        let s = f.press(0, "00000000-0000-4000-8000-0000000000a1").await;
        assert_eq!(s.state, MergeState::Merging);
        assert_eq!(s.progress_words().as_deref(), Some("merging 1 of 2"));
        assert!(!s.card(), "no card while it merges");

        // #3 becomes ready mid-run: it is not taken.
        f.store_snap(&snap(3, "f3", "f2", &prs[2].3)).await;
        f.mergeable(1, &prs[0].3, "main");
        f.pass().await;
        assert_eq!(
            f.merges(),
            [(1, prs[0].3.clone())],
            "#1 at its approved head"
        );
        f.landed(&prs, 1).await;
        assert_eq!(
            f.status(0).await.progress_words().as_deref(),
            Some("merging 2 of 2")
        );

        f.mergeable(2, &prs[1].3, "main");
        f.pass().await;
        assert_eq!(
            f.merges(),
            [(1, prs[0].3.clone()), (2, prs[1].3.clone())],
            "#2 next, at its approved head"
        );
        f.landed(&prs, 2).await;
        f.pass().await;
        f.pass().await;
        assert_eq!(f.merges().len(), 2, "#3 and #4 are not merged");
        let done = f.status(0).await;
        assert_eq!(done.state, MergeState::Merged);
        assert_eq!(done.progress.map(|p| (p.merged, p.total)), Some((2, 2)));

        // The owner's merge, not auto-merge's.
        assert_eq!(
            f.state
                .store
                .task_events(f.tasks[0])
                .await
                .unwrap()
                .iter()
                .filter(|e| e.kind == TaskEventKind::MergedFromUi)
                .count(),
            1
        );
        assert!(
            f.state
                .store
                .task_events(f.tasks[0])
                .await
                .unwrap()
                .iter()
                .all(|e| e.kind != TaskEventKind::AutoMerged)
        );
        let revert = RevertMarks::default();
        f.state
            .store
            .record_delivery_merge(&DeliveryMergeWrite {
                repo: "acme/web",
                number: 1,
                title: "PR 1",
                merge_sha: Some("cccc"),
                merged_at: f.state.clock.now(),
                merged_by: None,
                is_release: false,
                revert: &revert,
                body_read: false,
                files: &[],
                hunks: None,
                base_hunks: None,
                observed_at: None,
                additions: None,
                deletions: None,
                opened_at: None,
            })
            .await
            .unwrap();
        let m = f
            .state
            .store
            .delivery_merge("acme/web", 1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(m.merged_by_kind, MergedByKind::Ui, "not auto_merged");

        // The card returns for #3-#4.
        let stacks = f
            .state
            .delivery
            .merge_stacks(f.state.merger.as_deref(), None)
            .await
            .unwrap();
        let back: Vec<&MergeStatus> = stacks.iter().filter(|s| s.card()).collect();
        assert_eq!(back.len(), 1);
        assert_eq!(
            back[0].run().iter().map(|p| p.number).collect::<Vec<_>>(),
            [3, 4]
        );
    }
);

store_matrix!(
    stops_on_out_of_scope_push,
    |store: Arc<dyn Store>| async move {
        let (f, prs) = fx(store, 2).await;
        f.press(0, "00000000-0000-4000-8000-0000000000b1").await;
        f.mergeable(1, &prs[0].3, "main");
        f.pass().await;
        f.landed(&prs, 1).await;
        assert_eq!(f.status(0).await.state, MergeState::Merging);

        // #2 gets a push outside the approved scope: nothing more is sent, the run stops.
        let pushed = sha('x');
        let mut s2 = snap(2, "f2", "main", &pushed);
        s2.change.files.push(file("Cargo.toml", 1));
        f.store_snap(&s2).await;
        row(&f.state, 2, "f2", "main", &pushed, PrState::Open).await;
        f.mergeable(2, &pushed, "main");
        f.pass().await;
        f.pass().await;
        assert_eq!(f.merges().len(), 1, "nothing more is sent");
        let s = f.status(1).await;
        assert_eq!(s.state, MergeState::Stopped);
        assert!(
            s.reasons
                .iter()
                .any(|r| r.contains("PR #2 changed since your merge request: 1 file outside")),
            "{:?}",
            s.reasons
        );
        assert!(s.card(), "the card is back, asking again");
        assert!(s.approval_required(), "Cargo.toml is high risk");

        // Pressed again; then a push within the growth allowance keeps merging.
        f.press(1, "00000000-0000-4000-8000-0000000000b2").await;
        let grown = sha('y');
        let mut s2 = snap(2, "f2", "main", &grown);
        s2.change.files = vec![file("docs/guide.md", 12), file("Cargo.toml", 1)];
        f.store_snap(&s2).await;
        row(&f.state, 2, "f2", "main", &grown, PrState::Open).await;
        f.mergeable(2, &grown, "main");
        f.pass().await;
        assert_eq!(
            f.merges().last(),
            Some(&(2, grown.clone())),
            "merged at the grown head"
        );
    }
);

store_matrix!(
    stops_on_a_queue_removal,
    |store: Arc<dyn Store>| async move {
        let (f, prs) = fx(store, 1).await;
        f.press(0, "00000000-0000-4000-8000-0000000000c1").await;
        let mut s = snap(1, "f1", "main", &prs[0].3);
        s.merge_queue = Some(
            serde_json::from_value(json!({
                "entry": null,
                "removed": {
                    "id": "MQR_1",
                    "at": "2026-12-29T09:00:00Z",
                    "head_sha": prs[0].3,
                }
            }))
            .unwrap(),
        );
        f.store_snap(&s).await;
        f.pass().await;
        assert!(f.merges().is_empty(), "nothing is sent");
        let st = f.status(0).await;
        assert_eq!(st.state, MergeState::Stopped);
        assert!(
            st.reasons
                .iter()
                .any(|r| r.contains("removed from the merge queue at this head")),
            "{:?}",
            st.reasons
        );
    }
);

store_matrix!(merges_a_paused_pr_the_owner_asks_for, |store: Arc<
    dyn Store,
>| async move {
    let (f, prs) = fx(store, 1).await;
    let task = f.state.store.get_task(f.tasks[0]).await.unwrap().unwrap();
    let pr = f.state.store.task_prs(&[task.id]).await.unwrap().remove(0);
    let key = axle::store::PrKey {
        forge: "github".into(),
        host: f.host(),
        repo_path: "acme/web".into(),
        number: 1,
    };
    // Auto-merge paused on the PR: the owner's press still merges it.
    f.state
        .delivery
        .set_auto_merge_paused(None, &task, &pr, &key, true)
        .await
        .unwrap();
    f.press(0, "00000000-0000-4000-8000-0000000000e1").await;
    f.mergeable(1, &prs[0].3, "main");
    f.pass().await;
    assert_eq!(
        f.merges(),
        [(1, prs[0].3.clone())],
        "sent despite the pause"
    );
});

store_matrix!(
    a_decision_for_a_replaced_request_sends_nothing,
    |store: Arc<dyn Store>| async move {
        use axle::service::delivery::auto_merge::{AutoMergeRequest, MergeEffect};
        let (f, prs) = fx(store, 1).await;
        // The owner pressed again (a new request id) after the decision was made.
        f.press(0, "00000000-0000-4000-8000-0000000000f2").await;
        f.mergeable(1, &prs[0].3, "main");
        let task = f.state.store.get_task(f.tasks[0]).await.unwrap().unwrap();
        let pr = f.state.store.task_prs(&[task.id]).await.unwrap().remove(0);
        let key = axle::store::PrKey {
            forge: "github".into(),
            host: f.host(),
            repo_path: "acme/web".into(),
            number: 1,
        };
        let heads = vec![(1, prs[0].3.clone())];
        let req = AutoMergeRequest {
            key: &key,
            up_to: 1,
            heads: &heads,
            evidence: &[],
            stack: false,
            since: None,
            origin: Some(task.id),
            owner: true,
            owner_intent: Some("00000000-0000-4000-8000-0000000000f1"),
        };
        let client = f.state.merger.clone().unwrap();
        let e = f
            .state
            .delivery
            .engine_auto_merge(&client, &task, &pr, &req)
            .await;
        assert!(
            matches!(e, MergeEffect::Already(ref why) if why.contains("cancelled")),
            "{e:?}"
        );
        assert!(f.merges().is_empty(), "the stale decision sends nothing");
    }
);
