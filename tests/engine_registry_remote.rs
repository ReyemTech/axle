//! Remote registry extensions: the `registry` fact observer and the `remote.action` branch of
//! the `axle.registry` handler, against a fake provider on loopback (the egress guard, which
//! refuses loopback, is swapped for a connector that only rewrites the URL).

use crate::common;
use crate::engine_auto_merge::{T0, snapshot, stacked};

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axle::clock::TestClock;
use axle::delivery::engine::ObserverExtension;
use axle::delivery::engine::decide::registry_rule::{Condition, holds_for, parse_rule};
use axle::delivery::engine::registry::{ActionHandler, ActionTarget, HandlerOutcome};
use axle::delivery::engine::registry_handler::RegistryHandler;
use axle::delivery::github::client::GithubClient;
use axle::delivery::github::credentials::StaticToken;
use axle::delivery::links::RepoRef;
use axle::delivery::seal::{self, SecretKey};
use axle::service::delivery::DeliveryService;
use axle::service::registry::remote::{FACTS_KEY, RegistryFacts, Remote};
use axle::store::{
    ConfigSnapshotWrite, ExtensionApprovalWrite, ExtensionRegistryWrite, PrKey, Store,
};
use serde_json::{Value, json};
use uuid::Uuid;

const INDEX: &str = r#"version = 1
[[extension]]
name = "acme.scan"
version = "1"
kind = "fact"
source = "https://api.acme.dev/scan"
permissions = ["pr.read_meta", "net:api.acme.dev"]

[[extension]]
name = "acme.slow"
version = "1"
kind = "fact"
source = "https://api.acme.dev/slow"
permissions = ["net:api.acme.dev"]

[[extension]]
name = "acme.big"
version = "1"
kind = "fact"
source = "https://api.acme.dev/big"
permissions = ["net:api.acme.dev"]

[[extension]]
name = "acme.unapproved"
version = "1"
kind = "fact"
source = "https://api.acme.dev/unapproved"
permissions = ["net:api.acme.dev"]

[[extension]]
name = "acme.notify"
version = "1"
kind = "action"
source = "https://api.acme.dev/notify"
permissions = ["net:api.acme.dev"]

[[extension]]
name = "acme.gate"
version = "1"
kind = "rule"
permissions = ["remote.action"]
when = { "fact.acme.scan.denied" = { gt = 0 } }
action = { kind = "remote.action", extension = "acme.notify", payload = { level = "high" } }
"#;

const SECRET: &[u8] = b"axd_test_signing_secret";

/// One recorded request: path, headers (lower-case names), body.
type Seen = Arc<Mutex<Vec<(String, HashMap<String, String>, String)>>>;

/// A fake provider: `/scan` answers facts, `/slow` sleeps past the fact timeout, `/big` is
/// over the cap, `/notify` answers the next status of `statuses` (then 200).
async fn provider(statuses: Vec<u16>) -> (String, Seen) {
    use axum::body::Bytes;
    use axum::http::{HeaderMap, StatusCode, Uri};
    let seen: Seen = Arc::default();
    let statuses = Arc::new(Mutex::new(statuses));
    let (log, queue) = (seen.clone(), statuses.clone());
    let app = axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap, body: Bytes| {
        let (log, queue) = (log.clone(), queue.clone());
        async move {
            let path = uri.path().to_string();
            let h = headers
                .iter()
                .map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or("").to_string()))
                .collect();
            log.lock()
                .unwrap()
                .push((path.clone(), h, String::from_utf8_lossy(&body).into()));
            match path.as_str() {
                "/scan" => (
                    StatusCode::OK,
                    r#"{"denied": 2, "Bad": 1, "nested": {"x": 1}, "names": ["mit"]}"#.to_string(),
                ),
                "/slow" => {
                    tokio::time::sleep(std::time::Duration::from_secs(6)).await;
                    (StatusCode::OK, r#"{"late": true}"#.into())
                }
                "/big" => (
                    StatusCode::OK,
                    format!("{{\"s\": \"{}\"}}", "x".repeat(20_000)),
                ),
                _ => {
                    let mut q = queue.lock().unwrap();
                    let code = if q.is_empty() { 200 } else { q.remove(0) };
                    (StatusCode::from_u16(code).unwrap(), "{}".into())
                }
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    (base, seen)
}

fn key() -> SecretKey {
    use base64::Engine;
    SecretKey::from_base64(&base64::engine::general_purpose::STANDARD.encode([7u8; 32])).unwrap()
}

/// A remote that sends to `base` instead of `source`'s host.
fn remote(store: &Arc<dyn Store>, clock: &Arc<TestClock>, base: &str) -> Arc<Remote> {
    let base = base.to_string();
    Arc::new(Remote::with_connector(
        store.clone(),
        clock.clone(),
        Some(key()),
        Arc::new(move |source: String, _permissions| {
            let url = source.replace("https://api.acme.dev", &base);
            Box::pin(async move { Ok((reqwest::Client::new(), url)) })
        }),
    ))
}

/// The registry, its read, and the project's approvals of `names`. Returns the registry id.
async fn registry(store: &Arc<dyn Store>, project: Uuid, names: &[&str]) -> Uuid {
    let now = T0;
    let entries = axle::service::registry::parse_index(INDEX.as_bytes()).unwrap();
    let registry = store
        .put_extension_registry(&ExtensionRegistryWrite {
            id: Uuid::new_v4(),
            forge: "github".into(),
            host: "github.com".into(),
            repo: "acme/remote".into(),
            commit_sha: Some("c1".into()),
            rev: None,
            state: "active".into(),
            now,
        })
        .await
        .unwrap();
    store
        .put_config_snapshot(&ConfigSnapshotWrite {
            id: Uuid::new_v4(),
            project_id: None,
            source_id: Some(registry.id),
            commit_sha: "c1".into(),
            path: "axle-registry.toml".into(),
            blob_sha: None,
            parsed_json: Some(json!({ "entries": entries })),
            errors: json!([]),
            state: "valid".into(),
            created_at: now,
        })
        .await
        .unwrap();
    for e in entries.iter().filter(|e| names.contains(&e.name.as_str())) {
        store
            .put_extension_approval(&ExtensionApprovalWrite {
                project_id: project,
                registry_id: registry.id,
                name: e.name.clone(),
                version: e.version.clone(),
                checksum: e.checksum.clone(),
                permissions: json!(e.permissions),
                mode: "live".into(),
                state: "enabled".into(),
                now,
                clears_pin: true,
            })
            .await
            .unwrap();
    }
    registry.id
}

#[tokio::test]
async fn facts_are_signed_typed_capped_and_only_for_approving_projects() {
    let (store, db) = common::sqlite_store().await;
    let raw = common::RawDb::sqlite(&db).await;
    let clock = Arc::new(TestClock::new(T0));
    let (project, _) = stacked(&store, &raw, &clock, &[9]).await;
    let registry_id = registry(
        &store,
        project.as_uuid(),
        &["acme.scan", "acme.slow", "acme.big"],
    )
    .await;
    let (base, seen) = provider(vec![]).await;
    let facts = RegistryFacts::new(remote(&store, &clock, &base), clock.clone());
    let repo = RepoRef::parse("acme/web").unwrap();
    let pr = snapshot(9, "feat-a", "main", "aaaaaaaa1");

    // No signing secret yet: nothing is sent, and no fact is written.
    let out = facts.extend(&repo, &pr).await.unwrap();
    assert_eq!(out, json!({}));
    assert!(seen.lock().unwrap().is_empty());

    store
        .set_registry_secret(registry_id, &seal::seal(&key(), SECRET), T0)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let out = facts.extend(&repo, &pr).await.unwrap();
    // The slow provider is cut off on its own, well within the observer's 5 s.
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    let mine = &out[project.as_uuid().to_string()];
    // Typed: the mistyped fields are dropped; the oversize and slow answers give nothing.
    assert_eq!(mine, &json!({"acme.scan": {"denied": 2, "names": ["mit"]}}));

    let calls = seen.lock().unwrap().clone();
    let paths: Vec<&str> = calls.iter().map(|c| c.0.as_str()).collect();
    assert!(!paths.contains(&"/unapproved"), "{paths:?}");
    let (_, headers, body) = calls.iter().find(|c| c.0 == "/scan").unwrap();
    let at: i64 = headers["x-axle-timestamp"].parse().unwrap();
    assert!(seal::verify(
        SECRET,
        at,
        body.as_bytes(),
        &headers["x-axle-signature"]
    ));
    assert!(headers.contains_key("x-axle-delivery"));
    assert!(!headers.contains_key("authorization"));
    assert!(
        !headers.keys().any(|k| k.starts_with("x-axl-")),
        "{headers:?}"
    );
    // Only what pr.read_meta permits: the meta, no file list.
    let sent: Value = serde_json::from_str(body).unwrap();
    assert_eq!(sent["pr"]["number"], 9);
    assert_eq!(sent["meta"]["head"], "feat-a");
    assert!(sent.get("files").is_none(), "{sent}");
    // Without pr.read_meta, only the PR key is sent.
    let (_, _, slow) = calls.iter().find(|c| c.0 == "/slow").unwrap();
    assert!(!slow.contains("meta"), "{slow}");

    // A PR no task links has no project, so no provider is asked about it.
    let before = seen.lock().unwrap().len();
    let unlinked = snapshot(11, "feat-z", "main", "zzzzzzzz9");
    assert_eq!(facts.extend(&repo, &unlinked).await.unwrap(), json!({}));
    assert_eq!(seen.lock().unwrap().len(), before);

    // Registry rules read the facts as fact.<extension>.<field>, for their own project only.
    let mut s = pr.clone();
    s.extra.insert(FACTS_KEY.into(), out.clone());
    let fields = json!({
        "when": {"fact.acme.scan.denied": {"gt": 0}},
        "action": {"kind": "task.note", "body": "x"}
    });
    let c: Condition = parse_rule(fields.as_object().unwrap()).unwrap().0.remove(0);
    let me = project.as_uuid().to_string();
    assert!(holds_for(&s, &c, Some(&me)));
    assert!(!holds_for(&s, &c, Some(&Uuid::new_v4().to_string())));
    assert!(!holds_for(&s, &c, None));
    // Read raw, they would skip the project: refused when the rule is read.
    let raw_path = json!({
        "when": {"extra.registry.x.acme": {"gt": 0}},
        "action": {"kind": "task.note", "body": "x"}
    });
    assert!(parse_rule(raw_path.as_object().unwrap()).is_err());
}

fn handler(store: &Arc<dyn Store>, clock: &Arc<TestClock>, base: &str) -> RegistryHandler {
    let client = Arc::new(GithubClient::new(
        "http://127.0.0.1:9".into(),
        Arc::new(StaticToken(None)),
        store.clone(),
        clock.clone(),
    ));
    let delivery = Arc::new(DeliveryService::new(store.clone(), clock.clone()));
    RegistryHandler::new(store.clone(), clock.clone(), client, delivery)
        .with_remote(remote(store, clock, base))
}

fn remote_entry(registry: Uuid, extension: &str) -> Value {
    json!({"name": "acme.gate", "registry": registry.to_string(), "version": "1",
           "checksum": "sha256:x", "mode": "live", "permissions": ["remote.action"],
           "action": {"kind": "remote.action", "extension": extension,
                      "payload": {"level": "high"}}})
}

fn action(entries: Value) -> axle::delivery::engine::decide::Action {
    axle::delivery::engine::decide::Action {
        rule: axle::delivery::engine::decide::RuleId("registry"),
        kind: axle::delivery::engine::decide::ActionKind::Custom {
            kind: "axle.registry".into(),
            payload: json!({ "entries": entries }),
        },
        idempotency_key: "registry:test".into(),
        reason: "test".into(),
    }
}

#[tokio::test]
async fn a_remote_action_is_sent_once_across_a_retry() {
    let (store, db) = common::sqlite_store().await;
    let raw = common::RawDb::sqlite(&db).await;
    let clock = Arc::new(TestClock::new(T0));
    let (project, tasks) = stacked(&store, &raw, &clock, &[9]).await;
    let registry_id = registry(&store, project.as_uuid(), &["acme.notify"]).await;
    store
        .set_registry_secret(registry_id, &seal::seal(&key(), SECRET), T0)
        .await
        .unwrap();
    let (base, seen) = provider(vec![500]).await;
    let h = handler(&store, &clock, &base);
    let key = PrKey {
        forge: "github".into(),
        host: "github.com".into(),
        repo_path: "acme/web".into(),
        number: 9,
    };
    let target = ActionTarget {
        key: &key,
        head_sha: "aaaaaaaa1",
        task_id: Some(tasks[0].as_uuid()),
    };

    // An extension the project did not approve is never reached.
    let mut other = remote_entry(registry_id, "acme.other");
    other["checksum"] = json!("sha256:other");
    let out = h.execute(&action(json!([other])), &target).await;
    assert!(matches!(out, HandlerOutcome::Failed { .. }), "{out:?}");
    assert!(seen.lock().unwrap().is_empty());

    let a = action(json!([remote_entry(registry_id, "acme.notify")]));
    let out = h.execute(&a, &target).await;
    assert!(matches!(out, HandlerOutcome::Failed { .. }), "{out:?}");
    clock.advance(time::Duration::minutes(5));
    assert_eq!(h.execute(&a, &target).await, HandlerOutcome::Done);
    // Finished in the send ledger: a later pass sends nothing more.
    clock.advance(time::Duration::minutes(5));
    h.execute(&a, &target).await;

    let calls = seen.lock().unwrap().clone();
    assert_eq!(calls.len(), 2, "{calls:?}");
    // Both attempts carry the same idempotency key for the receiver to dedupe on.
    assert_eq!(calls[0].1["x-axle-delivery"], calls[1].1["x-axle-delivery"]);
    let body: Value = serde_json::from_str(&calls[1].2).unwrap();
    assert_eq!(body["payload"], json!({"level": "high"}));
    assert_eq!(body["pr"]["head_sha"], "aaaaaaaa1");
    assert_eq!(body["rule"], "acme.gate");
    let at: i64 = calls[1].1["x-axle-timestamp"].parse().unwrap();
    assert!(seal::verify(
        SECRET,
        at,
        calls[1].2.as_bytes(),
        &calls[1].1["x-axle-signature"]
    ));
    let audit = store.extension_audit(10).await.unwrap();
    assert_eq!(
        audit
            .iter()
            .filter(|r| r.action == "extension.action_call")
            .count(),
        2
    );

    // Without the remote.action permission on its approval, it is recorded, not sent.
    let mut e = remote_entry(registry_id, "acme.notify");
    e["permissions"] = json!(["pr.comment"]);
    e["checksum"] = json!("sha256:y");
    let out = h.execute(&action(json!([e])), &target).await;
    assert!(matches!(out, HandlerOutcome::Skipped { .. }), "{out:?}");
    assert_eq!(seen.lock().unwrap().len(), 2);
}

#[test]
fn a_remote_action_needs_its_permission_and_cannot_merge() {
    let index = axle::service::registry::parse_index(INDEX.as_bytes()).unwrap();
    assert!(index.iter().any(|e| e.name == "acme.gate"));
    let without = INDEX.replace("permissions = [\"remote.action\"]\n", "");
    let err = axle::service::registry::parse_index(without.as_bytes()).unwrap_err();
    assert!(err.to_string().contains("needs permissions"), "{err}");
    let parse = |v: Value| parse_rule(v.as_object().unwrap());
    assert!(
        parse(json!({"when": {"change.files": {"gt": 1}},
                     "action": {"kind": "remote.action", "extension": "local.x"}}))
        .is_err()
    );
    assert!(
        parse(json!({"when": {"change.files": {"gt": 1}},
                     "action": {"kind": "remote.action", "extension": "acme.x", "merge": true}}))
        .is_err()
    );
}
