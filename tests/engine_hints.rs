//! Webhook hints to engine work: PRs directly, heads and branches through the stored
//! snapshots, the repo item for what cannot be resolved, and nothing for an untracked repo.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::delivery::engine::hints::{HintReport, enqueue_hints};
use axle::delivery::engine::model::{ForgeKind, ForgeRepo};
use axle::delivery::engine::webhook::WebhookHint;
use axle::domain::{DeliveryStage, SessionId};
use axle::http::AppState;
use axle::service::identity::{IdentityInput, IdentityService};
use axle::store::{REPO_WORK, SnapshotWrite, Store, WorkReason};
use serde_json::json;
use time::macros::datetime;

const T0: time::OffsetDateTime = datetime!(2026-12-09 9:00 UTC);
const HOST: &str = "github.com";

struct Fx {
    store: Arc<dyn Store>,
    state: AppState,
    _db: common::TempDb,
}

async fn fx(repos: &[&str]) -> Fx {
    let (store, db) = common::sqlite_store().await;
    let clock = Arc::new(TestClock::new(T0));
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store.clone(), clock.clone(), config);
    let (tok, _) = state.auth.create("test").await.unwrap();
    for repo in repos {
        let owner = IdentityService::resolve(
            &*store,
            &*clock,
            IdentityInput {
                project_key: Some(format!("github.com/{repo}")),
                host: "mac".into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: tok,
                folder: None,
            },
        )
        .await
        .unwrap();
        state
            .delivery
            .set_stages(&owner.project.unwrap(), vec![DeliveryStage::InPr])
            .await
            .unwrap();
    }
    Fx {
        store,
        state,
        _db: db,
    }
}

fn web() -> ForgeRepo {
    ForgeRepo {
        forge: ForgeKind::Github,
        host: HOST.into(),
        path: "acme/web".into(),
    }
}

impl Fx {
    async fn snapshot(&self, number: i64, head: &str, state: &str, source: &str, target: &str) {
        let key = web().key(number);
        let snap = json!({ "change": { "source_branch": source, "target_branch": target } });
        self.store
            .upsert_pr_snapshot(&SnapshotWrite {
                key: &key,
                head_sha: head,
                base_sha: "b",
                state,
                draft: false,
                ci: "passing",
                merge_state: "clean",
                patch_hash: None,
                snapshot: &snap,
                credential: "env:AXL_GITHUB_TOKEN",
                taken_at: T0,
            })
            .await
            .unwrap();
    }

    /// The queued numbers of acme/web, sorted, each checked to be a nudge due at T0.
    async fn queued(&self) -> Vec<i64> {
        let mut out = vec![];
        for n in [REPO_WORK, 1, 2, 3, 4, 5, 6, 7, 8, 9] {
            if let Some(w) = self.store.engine_work(&web().key(n)).await.unwrap() {
                assert_eq!(w.reason, WorkReason::Nudge);
                assert_eq!(w.not_before, T0);
                out.push(n);
            }
        }
        out
    }

    async fn run(&self, hints: &[WebhookHint]) -> HintReport {
        enqueue_hints(&*self.store, &web(), hints, None, T0)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn pr_hint_enqueues_pr() {
    let f = fx(&["acme/web"]).await;
    let r = f.run(&[WebhookHint::Pr(7)]).await;
    assert_eq!(
        r,
        HintReport {
            enqueued: 1,
            tracked: true
        }
    );
    assert_eq!(f.queued().await, vec![7]);
}

#[tokio::test]
async fn head_hint_resolves_from_snapshots() {
    let f = fx(&["acme/web"]).await;
    f.snapshot(1, "aaa", "open", "feat/a", "main").await;
    f.snapshot(2, "bbb", "open", "feat/b", "main").await;
    let r = f.run(&[WebhookHint::Head("AAA".into())]).await;
    assert_eq!(r.enqueued, 1);
    assert_eq!(f.queued().await, vec![1]);
}

#[tokio::test]
async fn branch_hint_matches_source_and_target() {
    let f = fx(&["acme/web"]).await;
    f.snapshot(1, "a", "open", "feat/a", "main").await;
    f.snapshot(2, "b", "open", "feat/b", "feat/a").await; // stacked on #1
    f.snapshot(3, "c", "open", "feat/c", "main").await;
    f.snapshot(4, "d", "merged", "feat/a", "main").await; // not open
    f.run(&[WebhookHint::Branch("feat/a".into())]).await;
    assert_eq!(f.queued().await, vec![1, 2]);
}

#[tokio::test]
async fn unmatched_head_enqueues_repo() {
    let f = fx(&["acme/web"]).await;
    f.snapshot(1, "aaa", "open", "feat/a", "main").await;
    f.run(&[WebhookHint::Head("zzz".into())]).await;
    assert_eq!(f.queued().await, vec![REPO_WORK]);
    let g = fx(&["acme/web"]).await;
    g.run(&[WebhookHint::Branch("nobody".into())]).await;
    assert_eq!(g.queued().await, vec![REPO_WORK]);
}

#[tokio::test]
async fn releases_enqueue_repo() {
    let f = fx(&["acme/web"]).await;
    f.run(&[WebhookHint::Releases]).await;
    assert_eq!(f.queued().await, vec![REPO_WORK]);
}

#[tokio::test]
async fn duplicate_hints_enqueue_once() {
    let f = fx(&["acme/web"]).await;
    f.snapshot(5, "abc", "open", "feat/x", "main").await;
    let r = f
        .run(&[
            WebhookHint::Head("abc".into()),
            WebhookHint::Pr(5),
            WebhookHint::Pr(5),
        ])
        .await;
    assert_eq!(r.enqueued, 1);
    assert_eq!(f.queued().await, vec![5]);
}

#[tokio::test]
async fn untracked_repo_is_ignored() {
    let f = fx(&["acme/other"]).await;
    let r = f.run(&[WebhookHint::Pr(7), WebhookHint::Releases]).await;
    assert_eq!(r, HintReport::default());
    assert!(f.queued().await.is_empty());
    let none = fx(&[]).await;
    assert_eq!(none.run(&[WebhookHint::Pr(1)]).await, HintReport::default());
}

impl Fx {
    /// A stored snapshot of #`number` into `target`, in the merge queue when `queued`.
    async fn queued_snapshot(&self, number: i64, state: &str, target: &str, queued: bool) {
        let key = web().key(number);
        let entry = if queued {
            json!({ "state": "queued", "position": 1, "enqueued_at": null })
        } else {
            serde_json::Value::Null
        };
        let snap = json!({
            "change": { "source_branch": format!("feat/{number}"), "target_branch": target },
            "merge_queue": { "entry": entry }
        });
        self.store
            .upsert_pr_snapshot(&SnapshotWrite {
                key: &key,
                head_sha: "h",
                base_sha: "b",
                state,
                draft: false,
                ci: "passing",
                merge_state: "clean",
                patch_hash: None,
                snapshot: &snap,
                credential: "env:AXL_GITHUB_TOKEN",
                taken_at: T0,
            })
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn queue_hint_rereads_the_open_prs_queued_into_the_base() {
    let f = fx(&["acme/web"]).await;
    f.queued_snapshot(1, "open", "main", true).await;
    f.queued_snapshot(2, "open", "main", true).await;
    f.queued_snapshot(3, "open", "main", false).await; // not queued
    f.queued_snapshot(4, "open", "release", true).await; // another base
    f.queued_snapshot(5, "merged", "main", true).await; // not open
    f.snapshot(6, "x", "open", "feat/6", "main").await; // no queue view
    let r = f
        .run(&[WebhookHint::Queue("main".into()), WebhookHint::Pr(7)])
        .await;
    assert_eq!(r.enqueued, 3);
    assert_eq!(f.queued().await, vec![1, 2, 7]);
}

#[tokio::test]
async fn queue_hint_matching_nothing_reads_the_repo_only_without_a_pr() {
    let f = fx(&["acme/web"]).await;
    f.run(&[WebhookHint::Queue("main".into()), WebhookHint::Pr(7)])
        .await;
    assert_eq!(f.queued().await, vec![7], "the named PR is enough");
    let g = fx(&["acme/web"]).await;
    g.run(&[WebhookHint::Queue("main".into())]).await;
    assert_eq!(g.queued().await, vec![REPO_WORK]);
}

/// A merge group of acme/web never touches acme/api's PRs with the same numbers.
#[tokio::test]
async fn queue_hint_stays_in_its_repository() {
    let f = fx(&["acme/web", "acme/api"]).await;
    let api = ForgeRepo {
        path: "acme/api".into(),
        ..web()
    };
    let snap = json!({ "change": { "source_branch": "feat/1", "target_branch": "main" },
                       "merge_queue": { "entry": { "state": "queued", "position": 1 } } });
    f.store
        .upsert_pr_snapshot(&SnapshotWrite {
            key: &api.key(1),
            head_sha: "h",
            base_sha: "b",
            state: "open",
            draft: false,
            ci: "passing",
            merge_state: "clean",
            patch_hash: None,
            snapshot: &snap,
            credential: "env:AXL_GITHUB_TOKEN",
            taken_at: T0,
        })
        .await
        .unwrap();
    f.run(&[WebhookHint::Queue("main".into()), WebhookHint::Pr(7)])
        .await;
    assert_eq!(f.queued().await, vec![7]);
    assert!(f.store.engine_work(&api.key(1)).await.unwrap().is_none());
}

// A repository with a configured project is tracked without the followed-PR query (the
// in-flight scan); one only a followed PR names falls back to it, and is tracked too.
#[tokio::test]
async fn followed_pr_repo_is_tracked_without_project_repo() {
    use axle::delivery::engine::queue::repo_tracked;
    use axle::service::tasks::{Caller, NewTask};

    let f = fx(&["acme/web"]).await;
    let counted = common::pausing_store::PausingStore::new(f.store.clone());
    assert!(repo_tracked(&*counted, &web(), T0).await.unwrap());
    assert_eq!(counted.calls("followed_pr_repos"), 0);

    // acme/web is registered without stages here: a task of acme/api links a PR there.
    let f = fx(&["acme/api"]).await;
    f.store
        .upsert_project("github.com/acme/web", "web", T0)
        .await
        .unwrap();
    let api = f
        .store
        .get_project_by_key("github.com/acme/api")
        .await
        .unwrap()
        .unwrap();
    let task = f
        .state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: api.id,
                title: "cross".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    f.state
        .delivery
        .link_pr(Caller::Human, task.id, "https://github.com/acme/web/pull/3")
        .await
        .unwrap();
    let counted = common::pausing_store::PausingStore::new(f.store.clone());
    assert!(repo_tracked(&*counted, &web(), T0).await.unwrap());
    assert_eq!(counted.calls("followed_pr_repos"), 1);
    let other = ForgeRepo {
        path: "acme/other".into(),
        ..web()
    };
    assert!(!repo_tracked(&*counted, &other, T0).await.unwrap());
    // The hint path agrees: the followed repository gets its work.
    assert!(
        enqueue_hints(&*f.store, &web(), &[WebhookHint::Pr(3)], None, T0)
            .await
            .unwrap()
            .tracked
    );
}
