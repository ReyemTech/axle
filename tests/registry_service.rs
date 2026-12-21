//! `service::registry`: add, refresh, disable and remove against a stub GitHub, on both
//! stores. Bad indexes, a checksum that changes under the same version and a private
//! source address are refused.
use std::sync::{Arc, Mutex};

use axle::delivery::engine::github::{GithubForge, GithubForgeOptions};
use axle::delivery::github::credentials::StaticToken;
use axle::service::registry::{RegistryError, RegistryService};
use axle::store::Store;

use crate::common::pausing_store::PausingStore;
use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};
use time::macros::datetime;

#[derive(Clone, Default)]
struct Repo {
    commit: String,
    manifest: String,
}

type Shared = Arc<Mutex<Repo>>;

/// A stub GitHub serving one repo's commit list and `axle-registry.toml`.
async fn stub(repo: Shared) -> String {
    async fn commits(State(r): State<Shared>) -> Json<Value> {
        Json(json!([{ "sha": r.lock().unwrap().commit }]))
    }
    async fn contents(State(r): State<Shared>) -> Json<Value> {
        let m = r.lock().unwrap().manifest.clone();
        Json(json!({
            "sha": "blob",
            "encoding": "base64",
            "size": m.len(),
            "content": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &m),
        }))
    }
    let app = Router::new()
        .route("/repos/{o}/{r}/commits", get(commits))
        .route("/repos/{o}/{r}/contents/{*path}", get(contents))
        .with_state(repo);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

async fn service(store: Arc<dyn Store>, repo: Shared) -> RegistryService {
    let clock = Arc::new(axle::clock::TestClock::new(datetime!(2026-12-21 9:00 UTC)));
    let forge = GithubForge::new(
        stub(repo).await,
        Arc::new(StaticToken(None)),
        clock.clone(),
        GithubForgeOptions {
            concurrency: 2,
            budget_percent: None,
        },
    );
    RegistryService::new(store, clock, Arc::new(forge))
}

fn manifest(version: &str, rounds: u32) -> String {
    format!(
        r#"version = 1

[[extension]]
name = "acme.strict-review"
version = "{version}"
description = "Strict review."
kind = "settings"
set = {{ "review.max_rounds" = {rounds} }}

[[extension]]
name = "acme.licence-scan"
version = "0.4.0"
kind = "fact"
source = "https://api.acme.dev/axle/facts"
permissions = ["pr.read_meta", "net:api.acme.dev"]
"#
    )
}

fn sha(c: char) -> String {
    c.to_string().repeat(40)
}

store_matrix!(
    add_refresh_disable_remove,
    |store: Arc<dyn Store>| async move {
        let repo: Shared = Arc::new(Mutex::new(Repo {
            commit: sha('a'),
            manifest: manifest("1.0.0", 3),
        }));
        let svc = service(store, repo.clone()).await;
        let added = svc.add("Acme/Registry@v1", "owner").await.unwrap();
        assert_eq!(added.repo, "acme/registry");
        assert_eq!(added.rev.as_deref(), Some("v1"));
        assert_eq!(added.commit, Some(sha('a')));
        assert_eq!(added.state, "active");
        assert_eq!(added.entries.len(), 2);
        assert!(added.entries[0].checksum.starts_with("sha256:"));
        // The kind's own fields are kept with the entry.
        assert_eq!(
            added.entries[0].fields.get("set"),
            Some(&json!({ "review.max_rounds": 3 }))
        );
        assert_eq!(svc.list().await.unwrap(), vec![added.clone()]);

        // The same version with other content is refused; the last good read stays.
        *repo.lock().unwrap() = Repo {
            commit: sha('b'),
            manifest: manifest("1.0.0", 4),
        };
        match svc.refresh("acme/registry", "owner").await {
            Err(RegistryError::ChecksumChanged(names)) => {
                assert_eq!(names, vec!["acme.strict-review 1.0.0".to_string()])
            }
            other => panic!("expected a checksum refusal, got {other:?}"),
        }
        let listed = svc.list().await.unwrap();
        assert_eq!(listed[0].commit, Some(sha('a')));
        assert_eq!(listed[0].entries, added.entries);

        // A new version is an update, accepted.
        repo.lock().unwrap().manifest = manifest("1.1.0", 4);
        let refreshed = svc.refresh("acme/registry", "owner").await.unwrap();
        assert_eq!(refreshed.commit, Some(sha('b')));
        assert_eq!(refreshed.rev.as_deref(), Some("v1"));
        assert_eq!(refreshed.id, added.id);

        let disabled = svc.disable("acme/registry", "owner").await.unwrap();
        assert_eq!(disabled.state, "disabled");
        assert_eq!(
            svc.refresh("acme/registry", "owner").await.unwrap().state,
            "disabled"
        );
        svc.remove("acme/registry", "owner").await.unwrap();
        assert!(svc.list().await.unwrap().is_empty());
        assert!(matches!(
            svc.refresh("acme/registry", "owner").await,
            Err(RegistryError::NotFound(_))
        ));
        // Adding again starts over and turns it back on.
        let again = svc.add("acme/registry", "owner").await.unwrap();
        assert_eq!((again.id, again.state.as_str()), (added.id, "active"));
    }
);

store_matrix!(
    bad_indexes_are_refused,
    |store: Arc<dyn Store>| async move {
        let repo: Shared = Arc::new(Mutex::new(Repo {
            commit: sha('c'),
            manifest: String::new(),
        }));
        let svc = service(store, repo.clone()).await;
        let ext = |body: &str| format!("version = 1\n[[extension]]\n{body}\n");
        for (bad, why) in [
            ("not toml [".to_string(), "syntax"),
            ("version = 2\n".to_string(), "version"),
            (
                ext("name = \"acme.x\"\nversion = \"1\"\nkind = \"nope\""),
                "kind",
            ),
            (
                ext("name = \"NoOwner\"\nversion = \"1\"\nkind = \"settings\""),
                "name",
            ),
            (
                format!(
                    "{}[[extension]]\nname = \"acme.x\"\nversion = \"2\"\nkind = \"settings\"\n",
                    ext("name = \"acme.x\"\nversion = \"1\"\nkind = \"settings\"")
                ),
                "duplicate",
            ),
            (
                ext(
                    "name = \"acme.x\"\nversion = \"1\"\nkind = \"fact\"\nsource = \"https://api.acme.dev/\"",
                ),
                "host not permitted",
            ),
            (
                ext(
                    "name = \"acme.x\"\nversion = \"1\"\nkind = \"fact\"\nsource = \"http://api.acme.dev/\"\npermissions = [\"net:api.acme.dev\"]",
                ),
                "http",
            ),
            (
                ext(
                    "name = \"acme.x\"\nversion = \"1\"\nkind = \"fact\"\nsource = \"https://10.0.0.1/\"\npermissions = [\"net:10.0.0.1\"]",
                ),
                "private host",
            ),
            (
                ext(
                    "name = \"acme.x\"\nversion = \"1\"\nkind = \"settings\"\npermissions = [\"root\"]",
                ),
                "permission",
            ),
            (
                format!("version = 1\n# {}\n", "x".repeat(300 * 1024)),
                "oversize",
            ),
        ] {
            repo.lock().unwrap().manifest = bad;
            let got = svc.add("acme/registry", "owner").await;
            assert!(
                matches!(
                    got,
                    Err(RegistryError::Invalid(_)) | Err(RegistryError::Forge(_))
                ),
                "{why}: {got:?}"
            );
        }
        assert!(svc.list().await.unwrap().is_empty());
        assert!(matches!(
            svc.add("not-a-repo", "owner").await,
            Err(RegistryError::BadSpec(_))
        ));
    }
);

store_matrix!(
    a_dropped_version_republished_with_other_content_is_refused,
    |store: Arc<dyn Store>| async move {
        let repo: Shared = Arc::new(Mutex::new(Repo {
            commit: sha('a'),
            manifest: manifest("1.0.0", 3),
        }));
        let svc = service(store, repo.clone()).await;
        svc.add("acme/registry", "owner").await.unwrap();
        // 1.0.0 is dropped for 1.1.0 ...
        *repo.lock().unwrap() = Repo {
            commit: sha('b'),
            manifest: manifest("1.1.0", 4),
        };
        let good = svc.refresh("acme/registry", "owner").await.unwrap();
        // ... then 1.0.0 comes back (a rollback) with other content than it first had.
        *repo.lock().unwrap() = Repo {
            commit: sha('c'),
            manifest: manifest("1.0.0", 9),
        };
        match svc.refresh("acme/registry", "owner").await {
            Err(RegistryError::ChecksumChanged(names)) => {
                assert_eq!(names, vec!["acme.strict-review 1.0.0".to_string()])
            }
            other => panic!("expected a checksum refusal, got {other:?}"),
        }
        assert_eq!(svc.list().await.unwrap(), vec![good]);
    }
);

store_matrix!(a_failed_re_add_keeps_the_recorded_revision, |store: Arc<
    dyn Store,
>| async move {
    let paused = PausingStore::new(store);
    let repo: Shared = Arc::new(Mutex::new(Repo {
        commit: sha('a'),
        manifest: manifest("1.0.0", 3),
    }));
    let svc = service(paused.clone(), repo.clone()).await;
    let first = svc.add("acme/registry@v1", "owner").await.unwrap();
    // v2 resolves to the same commit, and to a new one: the publish fails both times.
    for commit in ['a', 'b'] {
        repo.lock().unwrap().commit = sha(commit);
        paused.fail_once("publish_registry_read");
        assert!(svc.add("acme/registry@v2", "owner").await.is_err());
        let listed = svc.list().await.unwrap();
        assert_eq!(
            listed,
            vec![first.clone()],
            "after a failed add at {commit}"
        );
        let refreshed = svc.refresh("acme/registry", "owner").await.unwrap();
        assert_eq!(refreshed.rev.as_deref(), Some("v1"));
    }
    let second = svc.add("acme/registry@v2", "owner").await.unwrap();
    assert_eq!(second.rev.as_deref(), Some("v2"));
});

store_matrix!(
    racing_first_adds_file_the_read_under_the_winning_id,
    |store: Arc<dyn Store>| async move {
        let paused = PausingStore::new(store);
        let repo: Shared = Arc::new(Mutex::new(Repo {
            commit: sha('a'),
            manifest: manifest("1.0.0", 3),
        }));
        let svc = Arc::new(service(paused.clone(), repo.clone()).await);
        // A reads commit a and is held at its registry write ...
        let mut held = paused.pause_at("publish_registry_read");
        let a = tokio::spawn({
            let svc = svc.clone();
            async move { svc.add("acme/registry", "owner").await }
        });
        held.reached().await;
        // ... while B, also a first add, reads commit b and inserts the row.
        repo.lock().unwrap().commit = sha('b');
        let b = svc.add("acme/registry", "owner").await.unwrap();
        held.resume();
        let a = a.await.unwrap().unwrap();
        assert_eq!(a.id, b.id, "the upsert keeps the first row");
        assert_eq!(a.commit, Some(sha('a')));
        let listed = svc.list().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].commit, Some(sha('a')));
        assert_eq!(listed[0].entries.len(), 2, "the winning id has A's read");
    }
);

store_matrix!(
    a_remove_during_a_refresh_wins,
    |store: Arc<dyn Store>| async move {
        let paused = PausingStore::new(store.clone());
        let repo: Shared = Arc::new(Mutex::new(Repo {
            commit: sha('a'),
            manifest: manifest("1.0.0", 3),
        }));
        let svc = Arc::new(service(paused.clone(), repo.clone()).await);
        svc.add("acme/registry", "owner").await.unwrap();
        // The refresh has looked the registry up and read commit b; it is held before it
        // publishes while the remove lands.
        repo.lock().unwrap().commit = sha('b');
        let mut held = paused.pause_at("publish_registry_read");
        let refresh = tokio::spawn({
            let svc = svc.clone();
            async move { svc.refresh("acme/registry", "owner").await }
        });
        held.reached().await;
        svc.remove("acme/registry", "owner").await.unwrap();
        held.resume();
        assert!(matches!(
            refresh.await.unwrap(),
            Err(RegistryError::NotFound(_))
        ));
        let rows = store.list_extension_registries().await.unwrap();
        assert_eq!(
            (rows[0].state.as_str(), rows[0].commit_sha.clone()),
            ("removed", Some(sha('a')))
        );
        assert!(
            store
                .latest_config_snapshot(rows[0].id, &sha('b'))
                .await
                .unwrap()
                .is_none(),
            "the refused read left no snapshot"
        );
    }
);

store_matrix!(
    a_refresh_superseded_by_a_re_add_moves_nothing,
    |store: Arc<dyn Store>| async move {
        let paused = PausingStore::new(store.clone());
        let repo: Shared = Arc::new(Mutex::new(Repo {
            commit: sha('a'),
            manifest: manifest("1.0.0", 3),
        }));
        let svc = Arc::new(service(paused.clone(), repo.clone()).await);
        svc.add("acme/registry@v1", "owner").await.unwrap();
        // The refresh reads v1 at commit b and is held; meanwhile an add moves to v2 at c.
        repo.lock().unwrap().commit = sha('b');
        let mut held = paused.pause_at("publish_registry_read");
        let refresh = tokio::spawn({
            let svc = svc.clone();
            async move { svc.refresh("acme/registry", "owner").await }
        });
        held.reached().await;
        repo.lock().unwrap().commit = sha('c');
        let readded = svc.add("acme/registry@v2", "owner").await.unwrap();
        held.resume();
        assert!(matches!(
            refresh.await.unwrap(),
            Err(RegistryError::Superseded)
        ));
        assert_eq!(svc.list().await.unwrap(), vec![readded]);
    }
);
