//! The workspace config repo: the binding's store rules and `service::config_sync` against a
//! stub GitHub, on both stores. A push queues a sync of the branch head, an unchanged blob is a no-op, a bad
//! file (or a bad `axle-registry.toml` beside it) is refused whole and the last good layer
//! stays, and gated keys wait as pending changes.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axle::clock::{Clock, TestClock};
use axle::delivery::engine::github::{GithubForge, GithubForgeOptions};
use axle::delivery::github::credentials::StaticToken;
use axle::domain::ProjectId;
use axle::service::config_sync::{ConfigSyncService, SyncOutcome, queue_project_pushes};
use axle::service::settings;
use axle::settings::Source;
use axle::store::{ConfigBindingWrite, ProjectConfigSyncFinish, Store, StuckEffectsQuery};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};
use time::Duration;
use time::macros::datetime;

/// The re-read interval while webhooks are unhealthy (no webhook is recorded here).
const EVERY: std::time::Duration = std::time::Duration::from_secs(300);
const NOW: time::OffsetDateTime = datetime!(2026-12-21 9:00 UTC);

fn sha(c: char) -> String {
    c.to_string().repeat(40)
}

/// The stub repo: the branch head and, per commit, its files.
#[derive(Default)]
struct Repo {
    head: String,
    files: HashMap<(String, String), String>,
    preset_reads: usize,
    unreadable: bool,
}

type Shared = Arc<Mutex<Repo>>;

async fn stub(repo: Shared) -> String {
    async fn info(State(r): State<Shared>) -> Response {
        if r.lock().unwrap().unreadable {
            return StatusCode::NOT_FOUND.into_response();
        }
        Json(json!({ "id": 7, "full_name": "Acme/Workspace", "default_branch": "main" }))
            .into_response()
    }
    async fn commits(State(r): State<Shared>) -> Response {
        let r = r.lock().unwrap();
        if r.unreadable {
            return StatusCode::NOT_FOUND.into_response();
        }
        Json(json!([{ "sha": r.head }])).into_response()
    }
    async fn contents(
        State(r): State<Shared>,
        Path((_, _, path)): Path<(String, String, String)>,
        axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
    ) -> Response {
        if path == ".axle/presets" {
            let commit = q.get("ref").cloned().unwrap_or_default();
            let r = r.lock().unwrap();
            if let Some(text) = r.files.get(&(commit.clone(), path.clone())) {
                return Json(json!({
                    "type": "file",
                    "sha": format!("{:x}", text.len()),
                    "encoding": "base64",
                    "size": text.len(),
                    "content": base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        text,
                    ),
                }))
                .into_response();
            }
            let entries = r.files.iter().filter(|((c, p), _)| {
                c == &commit && p.starts_with(".axle/presets/") && p.matches('/').count() == 2
            }).map(|((_, path), text)| json!({
                "path": path, "type": "file", "sha": format!("{:x}", text.len()), "size": text.len()
            })).collect::<Vec<_>>();
            if entries.is_empty() {
                return StatusCode::NOT_FOUND.into_response();
            }
            return Json(entries).into_response();
        }
        let key = (q.get("ref").cloned().unwrap_or_default(), path);
        let mut r = r.lock().unwrap();
        if key.1.starts_with(".axle/presets/") && key.1.ends_with(".toml") {
            r.preset_reads += 1;
        }
        // A directory (`skills`): its immediate children, as the contents API lists them.
        let dir = format!("{}/", key.1);
        let children: Vec<Value> = r
            .files
            .iter()
            .filter(|((c, p), _)| c == &key.0 && p.starts_with(&dir))
            .map(|((_, p), text)| {
                let rest = &p[dir.len()..];
                let (name, kind) = rest.split_once('/').map_or((rest, "file"), |(n, _)| (n, "dir"));
                json!({ "path": format!("{dir}{name}"), "type": kind, "sha": format!("{:x}", text.len()), "size": 0 })
            })
            .collect();
        if !r.files.contains_key(&key) && !children.is_empty() {
            return Json(children).into_response();
        }
        match r.files.get(&key) {
            Some(text) => Json(json!({
                // The blob SHA follows the content, as git's does.
                "sha": format!("{:x}", text.len() * 31 + text.bytes().map(usize::from).sum::<usize>()),
                "encoding": "base64",
                "size": text.len(),
                "content": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, text),
            }))
            .into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        }
    }
    let app = Router::new()
        .route("/repos/{o}/{r}", get(info))
        .route("/repos/{o}/{r}/commits", get(commits))
        .route("/repos/{o}/{r}/contents/{*path}", get(contents))
        .with_state(repo);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

async fn service_with_clock(
    store: Arc<dyn Store>,
    repo: Shared,
    clock: Arc<axle::clock::TestClock>,
) -> ConfigSyncService {
    let forge = GithubForge::new(
        stub(repo).await,
        Arc::new(StaticToken(None)),
        clock.clone(),
        GithubForgeOptions {
            concurrency: 2,
            budget_percent: None,
        },
    );
    ConfigSyncService::new(store, clock, Arc::new(forge))
}

/// Makes `commit` the head, holding `axle.toml` and, when given, `axle-registry.toml`.
fn push(repo: &Shared, commit: &str, toml: &str, registry: Option<&str>) {
    let mut r = repo.lock().unwrap();
    r.head = commit.to_string();
    r.files
        .insert((commit.into(), "axle.toml".into()), toml.to_string());
    if let Some(reg) = registry {
        r.files.insert(
            (commit.into(), "axle-registry.toml".into()),
            reg.to_string(),
        );
    }
}

async fn effective(store: &dyn Store, key: &str) -> (Value, Source) {
    let e = settings::effective(store, None).await.unwrap();
    let e = e.get(key).unwrap();
    (e.value.clone(), e.source)
}

store_matrix!(
    binding_queue_and_finish,
    |store: Arc<dyn Store>| async move {
        let s = store.as_ref();
        assert_eq!(s.get_config_binding().await.unwrap(), None);
        assert!(
            !s.queue_config_sync("acme/ws", "main", &sha('a'), NOW)
                .await
                .unwrap()
        );
        let write = |repo_id, branch: &str| ConfigBindingWrite {
            repo_id,
            repo: "acme/ws".into(),
            branch: branch.into(),
            trust_merges: false,
            now: NOW,
        };
        let b = s.put_config_binding(&write(7, "main")).await.unwrap();
        assert_eq!((b.repo_id, b.branch.as_str()), (7, "main"));
        assert!(!b.trust_merges);
        assert_eq!(b.pending_commit, None);
        // Another branch or repo is not queued; the bound one is, in any case.
        assert!(
            !s.queue_config_sync("acme/ws", "dev", &sha('a'), NOW)
                .await
                .unwrap()
        );
        assert!(
            !s.queue_config_sync("acme/other", "main", &sha('a'), NOW)
                .await
                .unwrap()
        );
        assert!(
            s.queue_config_sync("Acme/WS", "main", &sha('a'), NOW)
                .await
                .unwrap()
        );
        let later = NOW + time::Duration::minutes(2);
        // A push that lands during a sync stays queued.
        let claimed = s
            .claim_config_sync("t1", later, NOW)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claimed.sync_lease.as_deref(), Some("t1"));
        s.queue_config_sync("acme/ws", "main", &sha('b'), NOW)
            .await
            .unwrap();
        assert!(
            s.finish_config_sync("t1", Some(&sha('a')), Some(&sha('a')), None, NOW)
                .await
                .unwrap()
        );
        let b = s.get_config_binding().await.unwrap().unwrap();
        assert_eq!(b.pending_commit, Some(sha('b')));
        assert_eq!(b.synced_commit, Some(sha('a')));
        assert_eq!((b.synced_at, b.sync_lease), (Some(NOW), None));
        // A failure keeps the synced commit and sync time; the queue owns the retry while
        // pending_commit is cleared for the commit that was just processed.
        s.claim_config_sync("t2", later, NOW)
            .await
            .unwrap()
            .unwrap();
        s.finish_config_sync("t2", Some(&sha('b')), None, Some("boom"), later)
            .await
            .unwrap();
        let b = s.get_config_binding().await.unwrap().unwrap();
        assert_eq!(b.synced_at, Some(NOW));
        assert_eq!(
            (
                b.pending_commit.as_deref(),
                b.synced_commit.as_deref(),
                b.last_error.as_deref()
            ),
            (None, Some(sha('a').as_str()), Some("boom"))
        );
        // Error settlement uses the queue's retry delay; it is not immediately claimable.
        assert!(
            s.claim_config_sync("too-soon", later + time::Duration::minutes(1), later)
                .await
                .unwrap()
                .is_none()
        );
        let retry_at =
            later + axle::service::effects::EffectsService::backoff(2) + time::Duration::seconds(1);
        s.claim_config_sync("t3", retry_at + time::Duration::minutes(2), retry_at)
            .await
            .unwrap()
            .expect("config sync should be claimable after shared backoff");
        s.finish_config_sync("t3", Some(&sha('b')), Some(&sha('b')), None, NOW)
            .await
            .unwrap();
        let b = s.get_config_binding().await.unwrap().unwrap();
        assert_eq!((b.pending_commit, b.last_error), (None, None));
        // Periodic syncs have no pending commit. A failure still requeues the shared
        // effect, and a later periodic invocation rearms a successful (done) effect.
        s.claim_config_sync("periodic-error", later, NOW)
            .await
            .unwrap()
            .unwrap();
        s.finish_config_sync("periodic-error", None, None, Some("periodic boom"), NOW)
            .await
            .unwrap();
        assert!(
            s.claim_config_sync("periodic-early", later, NOW)
                .await
                .unwrap()
                .is_none()
        );
        let periodic_retry =
            NOW + axle::service::effects::EffectsService::backoff(1) + time::Duration::seconds(1);
        s.claim_config_sync(
            "periodic-retry",
            periodic_retry + time::Duration::minutes(2),
            periodic_retry,
        )
        .await
        .unwrap()
        .unwrap();
        s.finish_config_sync("periodic-retry", None, None, None, periodic_retry)
            .await
            .unwrap();
        assert!(
            s.claim_config_sync("periodic-next", later, NOW)
                .await
                .unwrap()
                .is_some()
        );
        s.finish_config_sync("periodic-next", None, None, None, NOW)
            .await
            .unwrap();
        // One sync holds the binding at a time, until it finishes or its lease ends; a sync
        // whose lease ended and was taken writes nothing.
        assert!(
            s.claim_config_sync("t4", later, NOW)
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(s.claim_config_sync("t5", later, NOW).await.unwrap(), None);
        assert!(
            s.claim_config_sync("t6", later, later)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            !s.finish_config_sync("t4", None, Some(&sha('c')), None, NOW)
                .await
                .unwrap()
        );
        assert_eq!(
            s.get_config_binding().await.unwrap().unwrap().synced_commit,
            Some(sha('b'))
        );
        assert!(
            s.finish_config_sync("t6", None, None, None, NOW)
                .await
                .unwrap()
        );
        // A re-bind releases the lease and fences its holder.
        s.claim_config_sync("t7", later, NOW)
            .await
            .unwrap()
            .unwrap();
        s.put_config_binding(&write(7, "main")).await.unwrap();
        assert!(
            !s.finish_config_sync("t7", None, None, None, NOW)
                .await
                .unwrap()
        );
        assert!(
            s.claim_config_sync("t8", later, NOW)
                .await
                .unwrap()
                .is_some()
        );
        // Re-binding the same repo keeps the sync state; another branch starts afresh.
        let mut trusted = write(7, "main");
        trusted.trust_merges = true;
        let b = s.put_config_binding(&trusted).await.unwrap();
        assert!(b.trust_merges);
        assert_eq!(b.synced_commit, Some(sha('b')));
        let b = s.put_config_binding(&write(7, "dev")).await.unwrap();
        assert_eq!((b.synced_commit, b.synced_at), (None, None));
    }
);

store_matrix!(
    config_sync_exhausted_expired_lease_becomes_dead,
    |store: Arc<dyn Store>| async move {
        let binding = ConfigBindingWrite {
            repo_id: 7,
            repo: "acme/ws".into(),
            branch: "main".into(),
            trust_merges: false,
            now: NOW,
        };
        store.put_config_binding(&binding).await.unwrap();
        let lease = time::Duration::minutes(2);
        for attempt in 0..10 {
            let now = NOW + lease * attempt;
            assert!(
                store
                    .claim_config_sync("crashed", now + lease, now)
                    .await
                    .unwrap()
                    .is_some(),
                "claim {attempt} should be available"
            );
        }

        let expired = NOW + lease * 10;
        assert!(
            store
                .claim_config_sync("after-crash", expired + lease, expired)
                .await
                .unwrap()
                .is_none(),
            "the exhausted lease must not be claimed again"
        );
        let stuck = store
            .list_stuck_effects(StuckEffectsQuery {
                now: expired,
                limit: 10,
            })
            .await
            .unwrap();
        let effect = stuck
            .iter()
            .find(|effect| effect.kind == "config_sync")
            .expect("exhausted config sync appears in the stuck effects view");
        assert_eq!(effect.state, "dead");
        assert_eq!(effect.attempts, effect.max_attempts);
        assert_eq!(
            store
                .get_config_binding()
                .await
                .unwrap()
                .unwrap()
                .sync_lease,
            None,
            "the compatibility lease mirror is cleared"
        );
    }
);

store_matrix!(repo_local_preset_waits_for_owner_approval, |store: Arc<
    dyn Store,
>| async move {
    let repo: Shared = Arc::default();
    let clock = Arc::new(TestClock::new(NOW));
    let svc = service_with_clock(store.clone(), repo.clone(), clock.clone()).await;
    let preset = "name = \"acme\"\ndescription = \"Acme tiers\"\ndefault = \"high\"\nhigh = [\"./deploy/\"]\nlow = [\"docs/**\"]\n";
    push(&repo, &sha('f'), "version = 1\n", None);
    repo.lock()
        .unwrap()
        .files
        .insert((sha('f'), ".axle/presets/acme.toml".into()), preset.into());
    for index in 0..51 {
        repo.lock().unwrap().files.insert(
            (sha('f'), format!(".axle/presets/readme-{index}.md")),
            "documentation".into(),
        );
    }
    let status = svc.bind("acme/workspace", None, false).await.unwrap();
    assert_eq!(status.pending_changes, 1);
    let pending = store.open_pending_changes().await.unwrap();
    assert_eq!(pending[0].kind, "local_presets");
    let live = store
        .live_config_snapshots()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.path == "axle.toml")
        .unwrap();
    assert_eq!(live.parsed_json.unwrap()["local_presets"], json!({}));
    axle::service::config_files::decide(&*store, NOW, pending[0].id, true, "owner")
        .await
        .unwrap();
    let live = store
        .live_config_snapshots()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.path == "axle.toml")
        .unwrap();
    let approved = live.parsed_json.unwrap()["local_presets"]["acme"].clone();
    assert_eq!(approved["low"], json!(["docs/**"]));
    assert_eq!(approved["high"], json!(["deploy/**"]));
    push(&repo, &sha('b'), "version = 1\n", None);
    store
        .queue_config_sync("acme/workspace", "main", &sha('b'), NOW)
        .await
        .unwrap();
    repo.lock().unwrap().files.insert(
        (sha('b'), ".axle/presets".into()),
        "a regular file, not a directory".into(),
    );
    assert_eq!(svc.sync().await.unwrap().outcome, "refused");
    clock.advance(Duration::seconds(5));
    let live = store
        .live_config_snapshots()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.path == "axle.toml")
        .unwrap();
    assert_eq!(live.commit_sha, sha('f'));
    push(&repo, &sha('d'), "version = 1\n", None);
    store
        .queue_config_sync("acme/workspace", "main", &sha('d'), NOW)
        .await
        .unwrap();
    repo.lock().unwrap().files.insert(
        (sha('d'), ".axle/presets/acme.toml".into()),
        "not = [toml".into(),
    );
    let refused = svc.sync().await.unwrap();
    assert_eq!(refused.outcome, "refused");
    clock.advance(Duration::seconds(5));
    let live = store
        .live_config_snapshots()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.path == "axle.toml")
        .unwrap();
    assert_eq!(live.commit_sha, sha('f'));
    push(&repo, &sha('e'), "version = 1\n", None);
    store
        .queue_config_sync("acme/workspace", "main", &sha('e'), NOW)
        .await
        .unwrap();
    repo.lock().unwrap().files.insert(
        (sha('e'), ".axle/presets/acme.toml".into()),
        "name = \"acme\"\ndescription = \"Bad glob\"\ndefault = \"low\"\nhigh = [\"src/[\"]\nlow = []\n".into(),
    );
    assert_eq!(svc.sync().await.unwrap().outcome, "refused");
    clock.advance(Duration::seconds(5));
    let live = store
        .live_config_snapshots()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.path == "axle.toml")
        .unwrap();
    assert_eq!(live.commit_sha, sha('f'));
    push(&repo, &sha('c'), "version = 1\n", None);
    store
        .queue_config_sync("acme/workspace", "main", &sha('c'), NOW)
        .await
        .unwrap();
    repo.lock().unwrap().files.insert(
        (sha('c'), ".axle/presets/acme.toml".into()),
        "name = \"acme\"\ndescription = \"Bad detect marker\"\ndefault = \"low\"\nhigh = []\nlow = []\ndetect = [{ file = \"Cargo.toml\", contains = 123 }]\n".into(),
    );
    assert_eq!(svc.sync().await.unwrap().outcome, "refused");
    clock.advance(Duration::seconds(5));
    let live = store
        .live_config_snapshots()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.path == "axle.toml")
        .unwrap();
    assert_eq!(live.commit_sha, sha('f'));
    push(&repo, &sha('9'), "version = 1\n", None);
    store
        .queue_config_sync("acme/workspace", "main", &sha('9'), NOW)
        .await
        .unwrap();
    {
        let mut r = repo.lock().unwrap();
        for index in 0..51 {
            r.files.insert(
                (sha('9'), format!(".axle/presets/preset-{index}.toml")),
                format!("name = \"preset-{index}\"\ndescription = \"Preset\"\ndefault = \"high\"\nhigh = []\nlow = []\n"),
            );
        }
        r.preset_reads = 0;
    }
    assert_eq!(svc.sync().await.unwrap().outcome, "refused");
    assert_eq!(
        repo.lock().unwrap().preset_reads,
        0,
        "over-limit preset files must be refused before content fetches"
    );
});

store_matrix!(
    sync_applies_refuses_and_noops,
    |store: Arc<dyn Store>| async move {
        let repo: Shared = Arc::default();
        let clock = Arc::new(TestClock::new(NOW));
        let svc = service_with_clock(store.clone(), repo.clone(), clock.clone()).await;
        let s = store.as_ref();
        push(
            &repo,
            &sha('a'),
            "version = 1\n[settings]\nwork.stall_minutes = 45\nreview.max_rounds = 7\n",
            None,
        );
        // Binding reads the repo's id and default branch, then syncs once.
        let status = svc.bind("acme/workspace", None, false).await.unwrap();
        let b = status.binding.unwrap();
        assert_eq!(
            (b.repo_id, b.repo.as_str(), b.branch.as_str()),
            (7, "acme/workspace", "main")
        );
        assert_eq!(b.synced_commit, Some(sha('a')));
        assert_eq!(status.live_commit, Some(sha('a')));
        // The ungated key applies; the gated one waits for the owner.
        assert_eq!(
            effective(s, "work.stall_minutes").await,
            (json!(45), Source::WorkspaceRepo)
        );
        assert_ne!(effective(s, "review.max_rounds").await.0, json!(7));
        assert_eq!(status.pending_changes, 1);

        // The same blob at a new commit is a no-op.
        push(
            &repo,
            &sha('b'),
            "version = 1\n[settings]\nwork.stall_minutes = 45\nreview.max_rounds = 7\n",
            None,
        );
        assert!(
            s.queue_config_sync("acme/workspace", "main", &sha('b'), NOW)
                .await
                .unwrap()
        );
        assert_eq!(svc.sync().await.unwrap().outcome, "unchanged");

        // A malformed file is refused whole; the last good layer stays.
        push(
            &repo,
            &sha('c'),
            "version = 1\n[settings]\nwork.stall_minutes = \"x\"\n",
            None,
        );
        assert!(
            s.queue_config_sync("acme/workspace", "main", &sha('c'), NOW)
                .await
                .unwrap()
        );
        let out = svc.sync().await.unwrap();
        assert_eq!(out.outcome, "refused");
        assert!(!out.errors.is_empty());
        let b = s.get_config_binding().await.unwrap().unwrap();
        assert_eq!(b.synced_commit, Some(sha('c')));
        assert!(b.last_error.is_some());
        assert_eq!(svc.status().await.unwrap().live_commit, Some(sha('a')));
        assert_eq!(effective(s, "work.stall_minutes").await.0, json!(45));
        clock.advance(Duration::seconds(5));

        // A bad registry index beside a good axle.toml refuses the commit too.
        push(
            &repo,
            &sha('d'),
            "version = 1\n[settings]\nwork.stall_minutes = 50\n",
            Some("version = 2\n"),
        );
        assert!(
            s.queue_config_sync("acme/workspace", "main", &sha('d'), NOW)
                .await
                .unwrap()
        );
        let out = svc.sync().await.unwrap();
        assert_eq!(out.outcome, "refused");
        assert!(out.errors[0].starts_with("axle-registry.toml: "), "{out:?}");
        assert_eq!(effective(s, "work.stall_minutes").await.0, json!(45));
        clock.advance(Duration::seconds(5));

        // A pushed commit is read by the next tick, and leaves the queue.
        push(
            &repo,
            &sha('e'),
            "version = 1\n[settings]\nwork.stall_minutes = 50\n",
            Some("version = 1\n"),
        );
        assert_eq!(svc.tick(EVERY).await.unwrap(), None);
        assert!(
            s.queue_config_sync("acme/workspace", "main", &sha('e'), NOW)
                .await
                .unwrap()
        );
        let out = svc.tick(EVERY).await.unwrap().unwrap();
        assert_eq!(
            (out.commit.as_str(), out.outcome),
            (sha('e').as_str(), "applied")
        );
        let b = s.get_config_binding().await.unwrap().unwrap();
        assert_eq!((b.pending_commit, b.last_error), (None, None));
        assert_eq!(effective(s, "work.stall_minutes").await.0, json!(50));
        // A late webhook for an older commit only nudges: the head is what applies.
        s.queue_config_sync("acme/workspace", "main", &sha('a'), NOW)
            .await
            .unwrap();
        let out = svc.tick(EVERY).await.unwrap().unwrap();
        assert_eq!(
            (out.commit.as_str(), out.outcome),
            (sha('e').as_str(), "unchanged")
        );
        assert_eq!(
            s.get_config_binding()
                .await
                .unwrap()
                .unwrap()
                .pending_commit,
            None
        );
        assert_eq!(effective(s, "work.stall_minutes").await.0, json!(50));
        // Removing gated review.max_rounds from the file replaced its pending change.
        assert_eq!(svc.status().await.unwrap().pending_changes, 0);

        // While another sync holds the binding, a sync says so and reads nothing.
        s.claim_config_sync("other", NOW + time::Duration::minutes(2), NOW)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(svc.sync().await.unwrap().outcome, "busy");
        s.finish_config_sync("other", None, None, None, NOW)
            .await
            .unwrap();
        // A missing axle.toml keeps the layer and says why.
        repo.lock().unwrap().head = sha('f');
        let out = svc.sync().await.unwrap();
        assert_eq!(out.outcome, "refused");
        assert_eq!(out.errors, vec!["axle.toml not found".to_string()]);
        assert_eq!(effective(s, "work.stall_minutes").await.0, json!(50));
    }
);

store_matrix!(a_lost_lease_fences_the_snapshot_write, |store: Arc<
    dyn Store,
>| async move {
    use axle::store::{ConfigSnapshotWrite, LEASE_LOST, StoreError};
    let s = store.as_ref();
    let bind = |repo_id| ConfigBindingWrite {
        repo_id,
        repo: "acme/ws".into(),
        branch: "main".into(),
        trust_merges: false,
        now: NOW,
    };
    let snapshot = |commit: &str| ConfigSnapshotWrite {
        id: uuid::Uuid::now_v7(),
        project_id: None,
        source_id: None,
        commit_sha: commit.to_string(),
        path: "axle.toml".into(),
        blob_sha: None,
        parsed_json: Some(json!({ "settings": {}, "lock": [] })),
        errors: json!([]),
        state: "applied".into(),
        created_at: NOW,
    };
    let lost = |r: Result<_, StoreError>| matches!(r, Err(StoreError::NotFound(LEASE_LOST)));
    let later = NOW + time::Duration::minutes(2);
    s.put_config_binding(&bind(7)).await.unwrap();
    s.claim_config_sync("old", later, NOW)
        .await
        .unwrap()
        .unwrap();
    // The owner re-binds between the old sync's check and its write: it writes nothing.
    s.put_config_binding(&bind(8)).await.unwrap();
    assert!(lost(
        s.apply_config_snapshot(&snapshot(&sha('a')), None, None, &[], Some("old"))
            .await
    ));
    assert!(s.live_config_snapshots().await.unwrap().is_empty());
    // The new binding's sync completes; the old one cannot overwrite it.
    s.claim_config_sync("new", later, NOW)
        .await
        .unwrap()
        .unwrap();
    let written = s
        .apply_config_snapshot(&snapshot(&sha('b')), None, None, &[], Some("new"))
        .await
        .unwrap()
        .unwrap();
    assert!(
        s.finish_config_sync("new", None, Some(&sha('b')), None, NOW)
            .await
            .unwrap()
    );
    assert!(lost(
        s.apply_config_snapshot(
            &snapshot(&sha('a')),
            Some(written.id),
            None,
            &[],
            Some("old")
        )
        .await
    ));
    let live = s.live_config_snapshots().await.unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].commit_sha, sha('b'));
});

store_matrix!(
    instructions_and_skills_from_the_workspace_repo_wait_for_review,
    |store: Arc<dyn Store>| async move {
        let repo: Shared = Arc::default();
        push(&repo, &sha('a'), "version = 1\n", None);
        {
            let mut r = repo.lock().unwrap();
            r.files.insert(
                (sha('a'), "instructions.md".into()),
                "Run the tests.".into(),
            );
            r.files.insert(
                (sha('a'), "skills/review/SKILL.md".into()),
                "---\nname: review\n---\nReview.".into(),
            );
        }
        let clock = Arc::new(TestClock::new(NOW));
        let svc = service_with_clock(store.clone(), repo.clone(), clock).await;
        store
            .put_config_binding(&ConfigBindingWrite {
                repo_id: 7,
                repo: "acme/workspace".into(),
                branch: "main".into(),
                trust_merges: false,
                now: NOW,
            })
            .await
            .unwrap();
        let out = svc.sync().await.unwrap();
        assert_eq!((out.outcome, out.pending), ("applied", 2), "{out:?}");
        let mut kinds: Vec<_> = store
            .open_pending_changes()
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.subject)
            .collect();
        kinds.sort();
        assert_eq!(kinds, ["workspace/agent.instructions", "workspace/sources"]);
        let sources = store.open_pending_changes().await.unwrap();
        let sources = sources.iter().find(|c| c.kind == "sources").unwrap();
        let to = sources.to_value.as_ref().unwrap();
        assert_eq!(to[0]["repo"], "acme/workspace");
        assert_eq!(to[0]["path"], "skills");
        assert_eq!(to[0]["rev"], sha('a'));
        // The same head again is a no-op.
        assert_eq!(svc.sync().await.unwrap().outcome, "unchanged");
    }
);

// ---- a project's own `.axle/config.toml` ----

/// Makes `commit` the head, holding `.axle/config.toml` when `toml` is given.
fn push_repo_file(repo: &Shared, commit: &str, toml: Option<&str>) {
    let mut r = repo.lock().unwrap();
    r.head = commit.to_string();
    if let Some(toml) = toml {
        r.files
            .insert((commit.into(), ".axle/config.toml".into()), toml.into());
    }
}

/// A project on `github.com/acme/web`, a stub repo and the service, at [`NOW`].
async fn project_setup(
    store: &Arc<dyn Store>,
) -> (ProjectId, Shared, Arc<TestClock>, ConfigSyncService) {
    let p = store
        .upsert_project("github.com/acme/web", "web", NOW)
        .await
        .unwrap()
        .id;
    let repo: Shared = Arc::default();
    let clock = Arc::new(TestClock::new(NOW));
    let svc = service_with_clock(store.clone(), repo.clone(), clock.clone()).await;
    (p, repo, clock, svc)
}

async fn project_value(store: &dyn Store, p: ProjectId, key: &str) -> (Value, Source) {
    let e = settings::effective(store, Some(p)).await.unwrap();
    let e = e.get(key).unwrap();
    (e.value.clone(), e.source)
}

/// The outcome of the one project sync a pass ran (`None`: none was due).
async fn tick_one(svc: &ConfigSyncService) -> Option<SyncOutcome> {
    let mut out = svc.tick_projects(EVERY).await.unwrap();
    assert!(out.len() <= 1, "{out:?}");
    out.pop().map(|(_, o)| o)
}

const STALL: &str = "work.stall_minutes";
/// A `stale_before` no read is older than: rows come due only at their `next_attempt_at`.
const FAR: time::OffsetDateTime = datetime!(2000-01-01 0:00 UTC);

fn stall(minutes: u32) -> String {
    format!("version = 1\n[settings]\nwork.stall_minutes = {minutes}\n")
}

store_matrix!(a_project_file_is_read_on_push_and_hourly, |store: Arc<
    dyn Store,
>| async move {
    let (p, repo, clock, svc) = project_setup(&store).await;
    push_repo_file(&repo, &sha('a'), Some(&stall(30)));
    // The first pass reads every project once.
    let out = tick_one(&svc).await.unwrap();
    assert_eq!(
        (out.outcome, out.commit.as_str()),
        ("applied", sha('a').as_str())
    );
    assert_eq!(
        project_value(&*store, p, STALL).await,
        (json!(30), Source::RepoFile)
    );
    // A new head is not read before a push or the next hourly read.
    push_repo_file(&repo, &sha('b'), Some(&stall(40)));
    clock.advance(Duration::minutes(1));
    assert_eq!(tick_one(&svc).await, None);
    // A push to another repo queues nothing; one to the project's repo is read at once.
    let now = clock.now();
    assert!(
        !queue_project_pushes(&*store, "acme/other", &sha('b'), now)
            .await
            .unwrap()
    );
    assert!(
        queue_project_pushes(&*store, "Acme/Web", &sha('b'), now)
            .await
            .unwrap()
    );
    assert_eq!(tick_one(&svc).await.unwrap().outcome, "applied");
    assert_eq!(project_value(&*store, p, STALL).await.0, json!(40));
    assert_eq!(tick_one(&svc).await, None);
    // The periodic re-read (hourly; `EVERY` here, as no webhook is healthy) picks up a
    // head no push announced.
    push_repo_file(&repo, &sha('c'), Some(&stall(50)));
    clock.advance(Duration::minutes(2));
    assert_eq!(tick_one(&svc).await, None);
    clock.advance(EVERY.try_into().unwrap());
    assert_eq!(tick_one(&svc).await.unwrap().outcome, "applied");
    assert_eq!(project_value(&*store, p, STALL).await.0, json!(50));
    // Unchanged on the next hourly read.
    clock.advance(EVERY.try_into().unwrap());
    assert_eq!(tick_one(&svc).await.unwrap().outcome, "unchanged");
});

store_matrix!(
    a_missing_project_file_clears_and_a_bad_one_keeps_the_last_good,
    |store: Arc<dyn Store>| async move {
        let (p, repo, clock, svc) = project_setup(&store).await;
        // A project that never had a file stores nothing.
        push_repo_file(&repo, &sha('a'), None);
        assert_eq!(tick_one(&svc).await.unwrap().outcome, "unchanged");
        assert!(store.live_config_snapshots().await.unwrap().is_empty());
        push_repo_file(&repo, &sha('b'), Some(&stall(30)));
        queue_project_pushes(&*store, "acme/web", &sha('b'), clock.now())
            .await
            .unwrap();
        assert_eq!(tick_one(&svc).await.unwrap().outcome, "applied");
        // A file that does not parse is refused whole: the last good one stays, and the
        // refusal is what the Settings page shows.
        push_repo_file(&repo, &sha('c'), Some("version = 1\n[settings\n"));
        queue_project_pushes(&*store, "acme/web", &sha('c'), clock.now())
            .await
            .unwrap();
        let out = tick_one(&svc).await.unwrap();
        assert_eq!(out.outcome, "refused", "{out:?}");
        assert!(!out.errors.is_empty());
        assert_eq!(
            project_value(&*store, p, STALL).await,
            (json!(30), Source::RepoFile)
        );
        let refused = store.refused_config_snapshots().await.unwrap();
        assert!(
            refused
                .iter()
                .any(|s| s.project_id == Some(p.as_uuid()) && s.commit_sha == sha('c'))
        );
        // The file removed: its values clear.
        push_repo_file(&repo, &sha('d'), None);
        queue_project_pushes(&*store, "acme/web", &sha('d'), clock.now())
            .await
            .unwrap();
        assert_eq!(tick_one(&svc).await.unwrap().outcome, "applied");
        assert_eq!(project_value(&*store, p, STALL).await.1, Source::Default);
        assert!(
            store
                .refused_config_snapshots()
                .await
                .unwrap()
                .iter()
                .all(|s| s.project_id != Some(p.as_uuid()))
        );
        // Still missing: a no-op.
        clock.advance(EVERY.try_into().unwrap());
        assert_eq!(tick_one(&svc).await.unwrap().outcome, "unchanged");
    }
);

store_matrix!(
    an_unreadable_project_repo_keeps_the_last_good_file_and_reports_the_read_error,
    |store: Arc<dyn Store>| async move {
        let (p, repo, clock, svc) = project_setup(&store).await;
        push_repo_file(&repo, &sha('a'), Some(&stall(30)));
        assert_eq!(tick_one(&svc).await.unwrap().outcome, "applied");
        repo.lock().unwrap().unreadable = true;
        clock.advance(EVERY.try_into().unwrap());
        let outcome = tick_one(&svc).await;
        assert!(
            outcome.is_none(),
            "unreadable repo must not apply a snapshot"
        );
        assert_eq!(project_value(&*store, p, STALL).await.0, json!(30));
        assert!(
            store
                .project_config_sync_error(p)
                .await
                .unwrap()
                .is_some_and(|e| e.contains("GitHub App access or repository read is unavailable"))
        );
    }
);

store_matrix!(
    the_workspace_lock_beats_a_synced_project_file,
    |store: Arc<dyn Store>| async move {
        let (p, repo, _clock, svc) = project_setup(&store).await;
        let ws =
            "version = 1\nlock = [\"work.stall_minutes\"]\n[settings]\nwork.stall_minutes = 10\n";
        axle::service::config_files::apply(
            &*store,
            NOW,
            &axle::service::config_files::FetchedFile {
                project: None,
                commit: "w1",
                blob_sha: "w1",
                text: ws,
                trusted: true,
                fence: None,
            },
        )
        .await
        .unwrap();
        push_repo_file(&repo, &sha('a'), Some(&stall(30)));
        assert_eq!(tick_one(&svc).await.unwrap().outcome, "applied");
        assert_eq!(
            project_value(&*store, p, STALL).await,
            (json!(10), Source::WorkspaceRepo)
        );
    }
);

store_matrix!(
    a_project_file_sources_apply_to_that_project_only,
    |store: Arc<dyn Store>| async move {
        let (p, repo, clock, svc) = project_setup(&store).await;
        let source = |extra: &str| {
            format!(
                "version = 1\n[[sources]]\nrepo = \"acme/skills\"\nrev = \"{}\"\n{extra}",
                sha('9')
            )
        };
        // Naming other projects is refused whole.
        push_repo_file(&repo, &sha('a'), Some(&source("applies_to = \"all\"\n")));
        let out = tick_one(&svc).await.unwrap();
        assert_eq!(out.outcome, "refused", "{out:?}");
        assert!(store.open_pending_changes().await.unwrap().is_empty());
        // Without it, the source waits for the owner and applies to this project alone.
        push_repo_file(&repo, &sha('b'), Some(&source("")));
        queue_project_pushes(&*store, "acme/web", &sha('b'), clock.now())
            .await
            .unwrap();
        let out = tick_one(&svc).await.unwrap();
        assert_eq!((out.outcome, out.pending), ("applied", 1), "{out:?}");
        let changes = store.open_pending_changes().await.unwrap();
        let c = changes.iter().find(|c| c.kind == "sources").unwrap();
        assert_eq!(c.subject, format!("{p}/sources"));
        let to = c.to_value.as_ref().unwrap();
        assert_eq!(to[0]["repo"], "acme/skills");
        assert_eq!(to[0]["applies_to"], json!([p.to_string()]));
    }
);

store_matrix!(
    a_project_sync_row_queues_retries_and_fences,
    |store: Arc<dyn Store>| async move {
        let p = store
            .upsert_project("github.com/acme/web", "web", NOW)
            .await
            .unwrap()
            .id;
        let until = NOW + Duration::minutes(2);
        let claimed = store
            .claim_project_config_syncs(&[p], 10, FAR, until, NOW)
            .await
            .unwrap();
        assert_eq!(claimed.len(), 1);
        let row = &claimed[0];
        assert_eq!(row.effect_key, p.as_uuid().to_string());
        // Held: not claimed twice.
        assert!(
            store
                .claim_project_config_syncs(&[p], 10, FAR, until, NOW)
                .await
                .unwrap()
                .is_empty()
        );
        // A push during the sync is read right after it.
        store
            .queue_project_config_sync(p, &sha('b'), NOW)
            .await
            .unwrap();
        let finish = |row: &axle::store::QueuedEffect, failed, next| ProjectConfigSyncFinish {
            id: row.id,
            token: row.lease_token.unwrap(),
            seen: row.payload_ref.clone(),
            failed,
            error_message: failed.then(|| "retry failed".to_string()),
            next,
            now: NOW,
        };
        let hour = NOW + Duration::hours(1);
        assert!(
            store
                .finish_project_config_sync(&finish(row, false, hour))
                .await
                .unwrap()
        );
        let again = store
            .claim_project_config_syncs(&[p], 10, FAR, until, NOW)
            .await
            .unwrap();
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].payload_ref, sha('b'));
        // A lost lease writes nothing: neither the finish nor the snapshot it fences.
        let stale = row.lease_token.unwrap().to_string();
        let write = axle::service::config_files::apply(
            &*store,
            NOW,
            &axle::service::config_files::FetchedFile {
                project: Some(p),
                commit: "r1",
                blob_sha: "r1",
                text: "version = 1\n",
                trusted: false,
                fence: Some(&stale),
            },
        )
        .await;
        assert!(
            matches!(
                write,
                Err(axle::store::StoreError::NotFound(axle::store::LEASE_LOST))
            ),
            "{write:?}"
        );
        assert!(store.live_config_snapshots().await.unwrap().is_empty());
        assert!(
            !store
                .finish_project_config_sync(&finish(row, false, hour))
                .await
                .unwrap()
        );
        // A failure retries at `next`; a success waits for the hourly read.
        assert!(
            store
                .finish_project_config_sync(&finish(&again[0], true, NOW + Duration::minutes(5)))
                .await
                .unwrap()
        );
        let at = NOW + Duration::minutes(5);
        let retry = store
            .claim_project_config_syncs(&[p], 10, FAR, at + Duration::minutes(2), at)
            .await
            .unwrap();
        assert_eq!(retry.len(), 1);
        assert_eq!(retry[0].payload_ref, "");
        let mut ok = finish(&retry[0], false, hour);
        ok.now = at;
        assert!(store.finish_project_config_sync(&ok).await.unwrap());
        assert!(
            store
                .claim_project_config_syncs(&[p], 10, FAR, hour, hour - Duration::seconds(1))
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store
                .claim_project_config_syncs(&[p], 10, FAR, hour + Duration::minutes(2), hour)
                .await
                .unwrap()
                .len(),
            1
        );
    }
);

store_matrix!(
    project_sync_error_message_survives_retry_and_clears_after_success,
    |store: Arc<dyn Store>| async move {
        let p = store
            .upsert_project("github.com/acme/web", "web", NOW)
            .await
            .unwrap()
            .id;
        let row = store
            .claim_project_config_syncs(&[p], 10, FAR, NOW + Duration::minutes(2), NOW)
            .await
            .unwrap()
            .pop()
            .unwrap();
        let failed = ProjectConfigSyncFinish {
            id: row.id,
            token: row.lease_token.unwrap(),
            seen: row.payload_ref,
            failed: true,
            error_message: Some("GitHub returned 502: upstream unavailable".into()),
            next: NOW + Duration::minutes(5),
            now: NOW,
        };
        assert!(store.finish_project_config_sync(&failed).await.unwrap());
        assert_eq!(
            store.project_config_sync_error(p).await.unwrap().as_deref(),
            Some("GitHub returned 502: upstream unavailable")
        );

        let retry = store
            .claim_project_config_syncs(
                &[p],
                10,
                FAR,
                NOW + Duration::minutes(7),
                NOW + Duration::minutes(5),
            )
            .await
            .unwrap()
            .pop()
            .unwrap();
        let success = ProjectConfigSyncFinish {
            id: retry.id,
            token: retry.lease_token.unwrap(),
            seen: retry.payload_ref,
            failed: false,
            error_message: None,
            next: NOW + Duration::hours(1),
            now: NOW + Duration::minutes(5),
        };
        assert!(store.finish_project_config_sync(&success).await.unwrap());
        assert_eq!(store.project_config_sync_error(p).await.unwrap(), None);
    }
);

store_matrix!(
    a_new_project_push_discards_an_old_attempt_error,
    |store: Arc<dyn Store>| async move {
        let p = store
            .upsert_project("github.com/acme/web", "web", NOW)
            .await
            .unwrap()
            .id;
        let initial = store
            .claim_project_config_syncs(&[p], 10, FAR, NOW + Duration::minutes(2), NOW)
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert!(
            store
                .finish_project_config_sync(&ProjectConfigSyncFinish {
                    id: initial.id,
                    token: initial.lease_token.unwrap(),
                    seen: initial.payload_ref,
                    failed: true,
                    error_message: Some("previous retry failed".into()),
                    next: NOW + Duration::minutes(1),
                    now: NOW,
                })
                .await
                .unwrap()
        );
        assert_eq!(
            store.project_config_sync_error(p).await.unwrap().as_deref(),
            Some("previous retry failed")
        );
        let old = store
            .claim_project_config_syncs(
                &[p],
                10,
                FAR,
                NOW + Duration::minutes(3),
                NOW + Duration::minutes(1),
            )
            .await
            .unwrap()
            .pop()
            .unwrap();
        store
            .queue_project_config_sync(p, &sha('b'), NOW)
            .await
            .unwrap();
        assert!(
            store
                .finish_project_config_sync(&ProjectConfigSyncFinish {
                    id: old.id,
                    token: old.lease_token.unwrap(),
                    seen: old.payload_ref,
                    failed: true,
                    error_message: Some("old commit failed to read".into()),
                    next: NOW + Duration::minutes(5),
                    now: NOW,
                })
                .await
                .unwrap()
        );
        assert_eq!(store.project_config_sync_error(p).await.unwrap(), None);

        let newer = store
            .claim_project_config_syncs(&[p], 10, FAR, NOW + Duration::minutes(2), NOW)
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(newer.payload_ref, sha('b'));
    }
);

store_matrix!(
    a_shorter_interval_makes_a_scheduled_project_sync_due,
    |store: Arc<dyn Store>| async move {
        let p = store
            .upsert_project("github.com/acme/web", "web", NOW)
            .await
            .unwrap()
            .id;
        let claim = |stale_before, now: time::OffsetDateTime| {
            let store = store.clone();
            async move {
                store
                    .claim_project_config_syncs(
                        &[p],
                        10,
                        stale_before,
                        now + Duration::minutes(2),
                        now,
                    )
                    .await
                    .unwrap()
            }
        };
        let row = claim(FAR, NOW).await.pop().unwrap();
        // Read while webhooks were healthy: next read in an hour.
        let finish = |row: &axle::store::QueuedEffect, failed, now: time::OffsetDateTime| {
            ProjectConfigSyncFinish {
                id: row.id,
                token: row.lease_token.unwrap(),
                seen: row.payload_ref.clone(),
                failed,
                error_message: failed.then(|| "retry failed".to_string()),
                next: now + Duration::hours(1),
                now,
            }
        };
        assert!(
            store
                .finish_project_config_sync(&finish(&row, false, NOW))
                .await
                .unwrap()
        );
        // Webhooks turn unhealthy (a 5-minute interval): due once the last read is that old.
        let later = NOW + Duration::minutes(4);
        assert!(claim(later - Duration::minutes(5), later).await.is_empty());
        let later = NOW + Duration::minutes(6);
        let row = claim(later - Duration::minutes(5), later)
            .await
            .pop()
            .unwrap();
        // A failed read waits for its backoff, however stale.
        assert!(
            store
                .finish_project_config_sync(&finish(&row, true, later))
                .await
                .unwrap()
        );
        let much_later = later + Duration::minutes(30);
        assert!(
            claim(much_later, later + Duration::minutes(1))
                .await
                .is_empty()
        );
    }
);

store_matrix!(
    an_oversized_project_file_is_refused_not_retried,
    |store: Arc<dyn Store>| async move {
        let (p, repo, clock, svc) = project_setup(&store).await;
        let big = format!("version = 1\n# {}\n", "x".repeat(130 * 1024));
        push_repo_file(&repo, &sha('a'), Some(&big));
        for _ in 0..12 {
            let out = tick_one(&svc).await.unwrap();
            assert_eq!(out.outcome, "refused", "{out:?}");
            assert!(out.errors[0].contains(".axle/config.toml"), "{out:?}");
            clock.advance(EVERY.try_into().unwrap());
        }
        let refused = store.refused_config_snapshots().await.unwrap();
        assert!(refused.iter().any(|s| s.project_id == Some(p.as_uuid())));
        let stuck = store
            .list_stuck_effects(StuckEffectsQuery {
                now: clock.now(),
                limit: 50,
            })
            .await
            .unwrap();
        assert!(stuck.iter().all(|e| e.state != "dead"), "{stuck:?}");
        // A fixed file applies.
        push_repo_file(&repo, &sha('b'), Some(&stall(30)));
        queue_project_pushes(&*store, "acme/web", &sha('b'), clock.now())
            .await
            .unwrap();
        assert_eq!(tick_one(&svc).await.unwrap().outcome, "applied");
        assert_eq!(
            project_value(&*store, p, STALL).await,
            (json!(30), Source::RepoFile)
        );
    }
);

store_matrix!(
    an_early_claimed_project_sync_is_reclaimable_after_its_lease,
    |store: Arc<dyn Store>| async move {
        let p = store
            .upsert_project("github.com/acme/web", "web", NOW)
            .await
            .unwrap()
            .id;
        let lease = Duration::minutes(2);
        let row = store
            .claim_project_config_syncs(&[p], 10, FAR, NOW + lease, NOW)
            .await
            .unwrap()
            .pop()
            .unwrap();
        let hour = NOW + Duration::hours(1);
        assert!(
            store
                .finish_project_config_sync(&ProjectConfigSyncFinish {
                    id: row.id,
                    token: row.lease_token.unwrap(),
                    seen: row.payload_ref.clone(),
                    failed: false,
                    error_message: None,
                    next: hour,
                    now: NOW,
                })
                .await
                .unwrap()
        );
        // Claimed early (stale under a shorter interval), then the sync dies without a finish.
        let early = NOW + Duration::minutes(6);
        let stale = early - Duration::minutes(5);
        assert_eq!(
            store
                .claim_project_config_syncs(&[p], 10, stale, early + lease, early)
                .await
                .unwrap()
                .len(),
            1
        );
        let held = early + Duration::minutes(1);
        assert!(
            store
                .claim_project_config_syncs(&[p], 10, FAR, held + lease, held)
                .await
                .unwrap()
                .is_empty()
        );
        // Right after the lease expires it is claimable again, long before the hour.
        let expired = early + lease;
        assert_eq!(
            store
                .claim_project_config_syncs(&[p], 10, FAR, expired + lease, expired)
                .await
                .unwrap()
                .len(),
            1
        );
    }
);

// The legacy `config_bindings` lease columns are a mirror older pods write: a claim, a fenced
// write and a finish follow the effects queue whatever they hold.
store_matrix_raw!(
    config_sync_legacy_columns_are_not_fences,
    |store: Arc<dyn Store>, raw: crate::common::RawDb| async move {
        let s = store.as_ref();
        s.put_config_binding(&ConfigBindingWrite {
            repo_id: 7,
            repo: "acme/ws".into(),
            branch: "main".into(),
            trust_merges: false,
            now: NOW,
        })
        .await
        .unwrap();
        assert!(
            s.queue_config_sync("acme/ws", "main", &sha('a'), NOW)
                .await
                .unwrap()
        );
        let later = NOW + Duration::minutes(2);
        let claimed = s
            .claim_config_sync("t1", later, NOW)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claimed.sync_lease.as_deref(), Some("t1"));
        // The mirror names another sync and a lapsed lease.
        raw.execute(
            "UPDATE config_bindings SET sync_lease = 't2', sync_lease_until = '2000-01-01T00:00:00Z'",
        )
        .await;
        let mid = NOW + Duration::minutes(1);
        assert_eq!(s.claim_config_sync("t2", later, mid).await.unwrap(), None);
        assert!(
            !s.finish_config_sync("t2", Some(&sha('a')), Some(&sha('a')), None, mid)
                .await
                .unwrap()
        );
        assert!(
            s.finish_config_sync("t1", Some(&sha('a')), Some(&sha('a')), None, mid)
                .await
                .unwrap()
        );
        assert!(
            !s.finish_config_sync("t1", Some(&sha('a')), Some(&sha('a')), None, mid)
                .await
                .unwrap(),
            "it settles once"
        );
        assert_eq!(
            s.get_config_binding().await.unwrap().unwrap().synced_commit,
            Some(sha('a'))
        );
    }
);

// A sync whose lease lapsed and was taken by another cannot write the workspace file, and a
// re-bind revokes the new holder's token as well.
store_matrix!(
    a_retaken_or_rebound_lease_fences_the_snapshot_write,
    |store: Arc<dyn Store>| async move {
        use axle::store::{ConfigSnapshotWrite, LEASE_LOST, StoreError};
        let s = store.as_ref();
        let bind = |repo_id| ConfigBindingWrite {
            repo_id,
            repo: "acme/ws".into(),
            branch: "main".into(),
            trust_merges: false,
            now: NOW,
        };
        let snapshot = || ConfigSnapshotWrite {
            id: uuid::Uuid::now_v7(),
            project_id: None,
            source_id: None,
            commit_sha: sha('a'),
            path: "axle.toml".into(),
            blob_sha: None,
            parsed_json: Some(json!({ "settings": {}, "lock": [] })),
            errors: json!([]),
            state: "applied".into(),
            created_at: NOW,
        };
        let lost = |r: Result<_, StoreError>| matches!(r, Err(StoreError::NotFound(LEASE_LOST)));
        s.put_config_binding(&bind(7)).await.unwrap();
        let lapse = NOW + Duration::minutes(2);
        s.claim_config_sync("old", lapse, NOW)
            .await
            .unwrap()
            .unwrap();
        s.claim_config_sync("new", lapse + Duration::minutes(2), lapse)
            .await
            .unwrap()
            .unwrap();
        assert!(lost(
            s.apply_config_snapshot(&snapshot(), None, None, &[], Some("old"))
                .await
        ));
        s.put_config_binding(&bind(8)).await.unwrap();
        assert!(lost(
            s.apply_config_snapshot(&snapshot(), None, None, &[], Some("new"))
                .await
        ));
        assert!(s.live_config_snapshots().await.unwrap().is_empty());
    }
);
