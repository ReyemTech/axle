//! Knowledge embeddings (step 5, `service::embeddings`) against fake providers, on both
//! backends: the worker pass embeds notes with the model tag, a model change re-embeds,
//! `knowledge_list` blends similarity with keywords, a down provider falls back to keyword
//! search and backs off, Bedrock calls are SigV4-signed, and the stored key is never
//! answered.

use crate::common;

use std::future::IntoFuture;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::delivery::seal::SecretKey;
use axle::domain::{FindingId, ProjectId, SessionId};
use axle::service::embeddings::{
    self, KeyInput, ProviderKind, embed_pending, query_embedding, status_line,
};
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::knowledge::{self, ListInput, PostInput};
use axle::settings::SettingScope;
use axle::store::{FindingKind, Store};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post as http_post;
use axum::{Json, Router};
use base64::Engine;
use serde_json::{Value, json};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-18 9:00 UTC);
const API_KEY: &str = "sk-test-0123456789-secret";
const AWS_SECRET: &str = "wJalrXUtnFEMI-test-secret";

/// What the fake provider saw, and whether it fails.
#[derive(Default)]
struct Fake {
    calls: AtomicUsize,
    fail: AtomicBool,
    /// Answers every embeddings request with this status when set.
    status: AtomicU16,
    auth: Mutex<Vec<String>>,
    paths: Mutex<Vec<String>>,
}

/// A vector over three concepts (storage, ui, auth) plus a small constant: notes on the
/// same concept are near, others nearly orthogonal.
fn vector(text: &str) -> Vec<f32> {
    let mut v = vec![0.0f32, 0.0, 0.0, 0.1];
    for w in text.to_lowercase().split(|c: char| !c.is_alphanumeric()) {
        let i = match w {
            "sqlite" | "postgres" | "database" | "storage" | "db" | "locking" => 0,
            "button" | "colour" | "css" | "ui" | "page" => 1,
            "login" | "token" | "auth" | "password" => 2,
            _ => continue,
        };
        v[i] += 1.0;
    }
    v
}

fn seen(fake: &Fake, headers: &HeaderMap, path: String) -> bool {
    fake.calls.fetch_add(1, Ordering::SeqCst);
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    fake.auth.lock().unwrap().push(auth.to_string());
    fake.paths.lock().unwrap().push(path);
    !fake.fail.load(Ordering::SeqCst)
}

async fn openai(
    State(fake): State<Arc<Fake>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !seen(&fake, &headers, "/v1/embeddings".into()) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let status = fake.status.load(Ordering::SeqCst);
    if status != 0 {
        return StatusCode::from_u16(status).unwrap().into_response();
    }
    // A text the model refuses (too long, say) fails its whole batch.
    if body["input"].to_string().contains("poison") {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let data: Vec<Value> = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .rev()
        .map(|(i, t)| json!({ "index": i, "embedding": vector(t.as_str().unwrap()) }))
        .collect();
    Json(json!({ "data": data })).into_response()
}

async fn bedrock(
    State(fake): State<Arc<Fake>>,
    Path(model): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    // Path decodes once: record the model as it was sent.
    let sent = model.replace(':', "%3A");
    if !seen(&fake, &headers, format!("/model/{sent}/invoke")) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    Json(json!({ "embedding": vector(body["inputText"].as_str().unwrap()) })).into_response()
}

/// A fake provider; its base URL.
async fn fake() -> (Arc<Fake>, String) {
    let fake = Arc::new(Fake::default());
    let app = Router::new()
        .route("/v1/embeddings", http_post(openai))
        .route("/model/{model}/invoke", http_post(bedrock))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    (fake, base)
}

fn secret_key() -> SecretKey {
    SecretKey::from_base64(&base64::engine::general_purpose::STANDARD.encode([7u8; 32])).unwrap()
}

async fn project(store: &Arc<dyn Store>) -> ProjectId {
    let clock = TestClock::new(T0);
    let me = IdentityService::resolve(
        &**store,
        &clock,
        IdentityInput {
            project_key: Some("github.com/acme/embeddings".into()),
            folder: None,
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: common::token(&**store).await,
        },
    )
    .await
    .unwrap();
    me.project.unwrap().id
}

async fn post(store: &dyn Store, project: ProjectId, title: &str, at: OffsetDateTime) -> FindingId {
    post_on(store, project, title, &[], at).await
}

async fn post_on(
    store: &dyn Store,
    project: ProjectId,
    title: &str,
    paths: &[&str],
    at: OffsetDateTime,
) -> FindingId {
    knowledge::post(
        store,
        project,
        None,
        PostInput {
            kind: FindingKind::Fact,
            title: title.into(),
            body: None,
            evidence: None,
            paths: paths.iter().map(|p| p.to_string()).collect(),
            symbol: None,
            task: None,
            tags: vec![],
            resolve: None,
        },
        at,
    )
    .await
    .unwrap()
    .posted
    .finding
    .id
}

async fn set(store: &dyn Store, key: &str, value: &str) {
    axle::service::settings::set(store, T0, SettingScope::User, key, &json!(value))
        .await
        .unwrap();
}

async fn configure(store: &dyn Store, provider: &str, base: &str, model: &str) {
    set(store, "knowledge.embeddings_provider", provider).await;
    set(store, "knowledge.embeddings_endpoint", base).await;
    set(store, "knowledge.embeddings_model", model).await;
}

/// The ids `knowledge_list` ranks for `query`, with the query's vector when embeddings give
/// one.
async fn search(
    store: &dyn Store,
    project: ProjectId,
    query: &str,
    now: OffsetDateTime,
) -> (Vec<FindingId>, bool) {
    let semantic = query_embedding(store, Some(&secret_key()), query, now).await;
    let blended = semantic.is_some();
    let input = ListInput {
        query: Some(query.into()),
        semantic,
        ..ListInput::default()
    };
    let ranked = knowledge::list(store, project, &input, (vec![], vec![]), now)
        .await
        .unwrap();
    (ranked.into_iter().map(|r| r.finding.id).collect(), blended)
}

async fn models(store: &dyn Store, ids: &[FindingId]) -> Vec<Option<String>> {
    let mut out = Vec::new();
    for id in ids {
        let (f, _) = store.get_finding(*id).await.unwrap().unwrap();
        out.push(f.embedding.map(|e| e.model));
    }
    out
}

store_matrix!(
    embeds_blends_and_reembeds,
    |store: Arc<dyn Store>| async move {
        let (fake, base) = fake().await;
        let p = project(&store).await;
        let key = secret_key();
        let sqlite = post(&*store, p, "sqlite locking under load", T0).await;
        let button = post(&*store, p, "button colour in dark mode", T0).await;
        let login = post(&*store, p, "login token expiry", T0).await;
        let refresh = post(&*store, p, "token refresh races", T0).await;

        // Off by default: no call, keyword search.
        embed_pending(&*store, Some(&key), T0).await.unwrap();
        assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
        assert_eq!(status_line(&*store).await, "off (keyword search)");
        assert_eq!(search(&*store, p, "storage", T0).await, (vec![], false));

        configure(&*store, "openai", &base, "m1").await;
        embeddings::store_key(
            &*store,
            Some(&key),
            ProviderKind::OpenAi,
            KeyInput::ApiKey(API_KEY.into()),
            T0,
        )
        .await
        .unwrap();
        embed_pending(&*store, Some(&key), T0).await.unwrap();
        let all = [sqlite, button, login, refresh];
        assert_eq!(
            models(&*store, &all).await,
            vec![Some("openai:m1".to_string()); 4]
        );
        assert_eq!(
            fake.auth.lock().unwrap().first().map(String::as_str),
            Some(format!("Bearer {API_KEY}").as_str())
        );
        assert_eq!(status_line(&*store).await, "on (openai:m1)");

        // By meaning: no note says "storage".
        assert_eq!(
            search(&*store, p, "storage", T0).await,
            (vec![sqlite], true)
        );

        // Blend: keyword and meaning, then meaning only, then keyword only (no vector yet).
        let page = post(&*store, p, "login page copy", T0 + Duration::minutes(1)).await;
        assert_eq!(
            search(&*store, p, "login", T0).await,
            (vec![login, refresh, page], true)
        );

        // A model change re-embeds every note, the new one too.
        set(&*store, "knowledge.embeddings_model", "m2").await;
        embed_pending(&*store, Some(&key), T0).await.unwrap();
        assert_eq!(
            models(&*store, &[sqlite, button, login, refresh, page]).await,
            vec![Some("openai:m2".to_string()); 5]
        );
    }
);

store_matrix!(provider_down_falls_back_to_keyword, |store: Arc<
    dyn Store,
>| async move {
    let (fake, base) = fake().await;
    let p = project(&store).await;
    let key = secret_key();
    let login = post(&*store, p, "login token expiry", T0).await;
    configure(&*store, "openai", &base, "m1").await;
    embeddings::store_key(
        &*store,
        Some(&key),
        ProviderKind::OpenAi,
        KeyInput::ApiKey(API_KEY.into()),
        T0,
    )
    .await
    .unwrap();
    fake.fail.store(true, Ordering::SeqCst);
    embed_pending(&*store, Some(&key), T0).await.unwrap();
    assert_eq!(models(&*store, &[login]).await, vec![None]);
    let line = status_line(&*store).await;
    assert!(
        line.starts_with("unreachable since 2026-12-18 09:00 UTC"),
        "{line}"
    );

    // While it backs off, search asks nothing and matches by keyword.
    let calls = fake.calls.load(Ordering::SeqCst);
    let now = T0 + Duration::seconds(10);
    assert_eq!(search(&*store, p, "login", now).await, (vec![login], false));
    assert_eq!(search(&*store, p, "auth", now).await, (vec![], false));
    embed_pending(&*store, Some(&key), now).await.unwrap();
    assert_eq!(fake.calls.load(Ordering::SeqCst), calls);

    // Back up after the backoff.
    fake.fail.store(false, Ordering::SeqCst);
    let later = T0 + Duration::seconds(31);
    embed_pending(&*store, Some(&key), later).await.unwrap();
    assert_eq!(
        models(&*store, &[login]).await,
        vec![Some("openai:m1".into())]
    );
    assert_eq!(status_line(&*store).await, "on (openai:m1)");
    assert_eq!(search(&*store, p, "auth", later).await, (vec![login], true));
});

store_matrix!(
    bedrock_signs_with_sigv4,
    |store: Arc<dyn Store>| async move {
        let (fake, base) = fake().await;
        let p = project(&store).await;
        let key = secret_key();
        let note = post(&*store, p, "sqlite locking under load", T0).await;
        configure(&*store, "bedrock", &base, "amazon.titan-embed-text-v2:0").await;
        set(&*store, "knowledge.embeddings_region", "eu-west-1").await;
        // An openai key is not a bedrock key.
        embeddings::store_key(
            &*store,
            Some(&key),
            ProviderKind::OpenAi,
            KeyInput::ApiKey(API_KEY.into()),
            T0,
        )
        .await
        .unwrap();
        embed_pending(&*store, Some(&key), T0).await.unwrap();
        assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
        assert!(
            status_line(&*store)
                .await
                .starts_with("off: no usable key for bedrock")
        );

        embeddings::store_key(
            &*store,
            Some(&key),
            ProviderKind::Bedrock,
            KeyInput::AwsKeys {
                access_key_id: "AKIDTEST".into(),
                secret_access_key: AWS_SECRET.into(),
            },
            T0,
        )
        .await
        .unwrap();
        embed_pending(&*store, Some(&key), T0).await.unwrap();
        assert_eq!(
            models(&*store, &[note]).await,
            vec![Some("bedrock:amazon.titan-embed-text-v2:0".into())]
        );
        let auth = fake.auth.lock().unwrap()[0].clone();
        assert!(
        auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIDTEST/20")
            && auth.contains("/eu-west-1/bedrock/aws4_request, SignedHeaders=content-type;host;x-amz-date, Signature="),
        "{auth}"
    );
        assert!(!auth.contains(AWS_SECRET));
        assert_eq!(
            fake.paths.lock().unwrap()[0],
            "/model/amazon.titan-embed-text-v2%3A0/invoke"
        );

        // Revoked: off again, without a call.
        assert!(
            embeddings::revoke_key(&*store, ProviderKind::Bedrock, T0)
                .await
                .unwrap()
        );
        assert!(
            !embeddings::revoke_key(&*store, ProviderKind::Bedrock, T0)
                .await
                .unwrap()
        );
        let later = T0 + Duration::hours(1);
        assert!(!search(&*store, p, "storage", later).await.1);
    }
);

#[tokio::test]
async fn the_key_is_never_answered() {
    const ADMIN: &str = "test-secret-0123456789";
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some(ADMIN.into()),
        "AXL_SECRET_KEY" => Some(base64::engine::general_purpose::STANDARD.encode([7u8; 32])),
        _ => None,
    })
    .unwrap();
    let (store, _file) = common::sqlite_store().await;
    let state = axle::http::AppState::new(store.clone(), Arc::new(TestClock::new(T0)), config);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, axle::http::router(state)).into_future());
    let http = reqwest::Client::new();
    let url = format!("{base}/v1/admin/findings/embeddings/openai/key");

    let res = http
        .put(&url)
        .json(&json!({ "api_key": API_KEY }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 401, "no owner, no key");
    let res = http
        .put(&url)
        .header("x-axl-admin-secret", ADMIN)
        .json(&json!({ "api_key": API_KEY }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let body = res.text().await.unwrap();
    assert!(!body.contains(API_KEY), "{body}");

    // Sealed at rest, and not listed as a GitHub credential.
    let row = store
        .forge_credential_sealed(
            embeddings::FORGE,
            "openai",
            axle::store::ForgeCredentialKind::Pat,
            axle::store::CredentialPurpose::Read,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!row.sealed.contains(API_KEY));
    assert!(!format!("{row:?}").contains(API_KEY));
    let res = http
        .get(format!("{base}/v1/admin/github/credentials"))
        .header("x-axl-admin-secret", ADMIN)
        .send()
        .await
        .unwrap();
    let body = res.text().await.unwrap();
    assert!(
        !body.contains(embeddings::FORGE) && !body.contains(API_KEY),
        "{body}"
    );

    let res = http
        .delete(&url)
        .header("x-axl-admin-secret", ADMIN)
        .send()
        .await
        .unwrap();
    assert_eq!(res.json::<Value>().await.unwrap()["revoked"], true);
}

store_matrix!(a_refused_note_does_not_block_the_rest, |store: Arc<
    dyn Store,
>| async move {
    let (_fake, base) = fake().await;
    let p = project(&store).await;
    let key = secret_key();
    let poison = post(&*store, p, "poison pill note", T0).await;
    let sqlite = post(&*store, p, "sqlite locking under load", T0).await;
    configure(&*store, "openai", &base, "m1").await;
    embeddings::store_key(
        &*store,
        Some(&key),
        ProviderKind::OpenAi,
        KeyInput::ApiKey(API_KEY.into()),
        T0,
    )
    .await
    .unwrap();
    embed_pending(&*store, Some(&key), T0).await.unwrap();
    assert_eq!(status_line(&*store).await, "on (openai:m1)");
    let (refused, _) = store.get_finding(poison).await.unwrap().unwrap();
    assert_eq!(refused.embedding.unwrap().vector, Vec::<f32>::new());
    assert_eq!(
        models(&*store, &[sqlite]).await,
        vec![Some("openai:m1".into())]
    );
    assert!(
        store
            .list_findings_needing_embedding("openai:m1", 10)
            .await
            .unwrap()
            .is_empty()
    );
    // Still found by keyword; the other by meaning.
    assert_eq!(search(&*store, p, "pill", T0).await, (vec![poison], true));
    assert_eq!(
        search(&*store, p, "storage", T0).await,
        (vec![sqlite], true)
    );
});

store_matrix!(
    an_idle_outage_is_noticed,
    |store: Arc<dyn Store>| async move {
        let (fake, base) = fake().await;
        let p = project(&store).await;
        let key = secret_key();
        post(&*store, p, "login token expiry", T0).await;
        configure(&*store, "openai", &base, "m1").await;
        embeddings::store_key(
            &*store,
            Some(&key),
            ProviderKind::OpenAi,
            KeyInput::ApiKey(API_KEY.into()),
            T0,
        )
        .await
        .unwrap();
        embed_pending(&*store, Some(&key), T0).await.unwrap();
        fake.fail.store(true, Ordering::SeqCst);

        // A failed query is recorded, so the next one does not wait on the provider.
        let now = T0 + Duration::seconds(1);
        assert!(!search(&*store, p, "login", now).await.1);
        assert!(status_line(&*store).await.starts_with("unreachable since"));
        let calls = fake.calls.load(Ordering::SeqCst);
        assert!(!search(&*store, p, "login", now).await.1);
        assert_eq!(fake.calls.load(Ordering::SeqCst), calls);

        // With nothing to embed, the job probes a provider it last saw failing, and a healthy
        // one every few minutes.
        fake.fail.store(false, Ordering::SeqCst);
        embed_pending(&*store, Some(&key), now + Duration::minutes(1))
            .await
            .unwrap();
        assert_eq!(status_line(&*store).await, "on (openai:m1)");
        fake.fail.store(true, Ordering::SeqCst);
        embed_pending(&*store, Some(&key), now + Duration::minutes(2))
            .await
            .unwrap();
        assert_eq!(status_line(&*store).await, "on (openai:m1)");
        embed_pending(&*store, Some(&key), now + Duration::minutes(7))
            .await
            .unwrap();
        assert!(status_line(&*store).await.starts_with("unreachable since"));
    }
);

store_matrix!(
    a_refused_key_marks_no_note,
    |store: Arc<dyn Store>| async move {
        let (fake, base) = fake().await;
        let p = project(&store).await;
        let key = secret_key();
        let note = post(&*store, p, "login token expiry", T0).await;
        configure(&*store, "openai", &base, "m1").await;
        embeddings::store_key(
            &*store,
            Some(&key),
            ProviderKind::OpenAi,
            KeyInput::ApiKey(API_KEY.into()),
            T0,
        )
        .await
        .unwrap();
        // A query the model refuses leaves the provider alone.
        fake.status.store(400, Ordering::SeqCst);
        assert!(!search(&*store, p, "login", T0).await.1);
        assert_eq!(
            status_line(&*store).await,
            "on (openai:m1), not checked yet"
        );

        fake.status.store(401, Ordering::SeqCst);
        embed_pending(&*store, Some(&key), T0).await.unwrap();
        assert_eq!(models(&*store, &[note]).await, vec![None]);
        assert!(status_line(&*store).await.starts_with("rejected since"));
    }
);

store_matrix!(newer_notes_never_crowd_out_a_keyword_match, |store: Arc<
    dyn Store,
>| async move {
    let p = project(&store).await;
    // The oldest note is the only keyword match on the asked path. Newer notes fill every
    // candidate read without the keyword filter (on the path) and with it (elsewhere).
    let old = post_on(&*store, p, "flaky retry in the loop", &["src/a.rs"], T0).await;
    for i in 0..200 {
        let at = T0 + Duration::minutes(1) + Duration::seconds(i);
        post_on(
            &*store,
            p,
            &format!("unrelated note {i}"),
            &["src/a.rs"],
            at,
        )
        .await;
        post_on(&*store, p, &format!("flaky elsewhere {i}"), &[], at).await;
    }
    for semantic in [
        None,
        Some(axle::store::FindingEmbedding {
            model: "m".into(),
            vector: vec![1.0],
        }),
    ] {
        let blended = semantic.is_some();
        let input = ListInput {
            paths: vec!["src/a.rs".into()],
            query: Some("flaky".into()),
            semantic,
            ..ListInput::default()
        };
        let now = T0 + Duration::hours(1);
        let ranked = knowledge::list(&*store, p, &input, (vec![], vec![]), now)
            .await
            .unwrap();
        assert_eq!(
            ranked.first().map(|r| r.finding.id),
            Some(old),
            "semantic: {blended}"
        );
        assert!(ranked[0].path_match);
    }
});

/// A doc is embedded from its title and the first 2000 characters of its body: the fake
/// refuses "poison", which this doc's body holds only past that opening.
store_matrix!(a_doc_is_embedded_from_its_opening, |store: Arc<
    dyn Store,
>| async move {
    let (_fake, base) = fake().await;
    let p = project(&store).await;
    let key = secret_key();
    let body = format!("{}\npoison", "a".repeat(2000));
    let doc = knowledge::post(
        &*store,
        p,
        None,
        PostInput {
            kind: FindingKind::Doc,
            title: "Roadmap".into(),
            body: Some(body),
            evidence: None,
            paths: vec![".planning/ROADMAP.md".into()],
            symbol: None,
            task: None,
            tags: vec![],
            resolve: None,
        },
        T0,
    )
    .await
    .unwrap()
    .posted
    .finding
    .id;
    configure(&*store, "openai", &base, "m1").await;
    embeddings::store_key(
        &*store,
        Some(&key),
        ProviderKind::OpenAi,
        KeyInput::ApiKey(API_KEY.into()),
        T0,
    )
    .await
    .unwrap();
    embed_pending(&*store, Some(&key), T0).await.unwrap();
    let (f, _) = store.get_finding(doc).await.unwrap().unwrap();
    assert!(!f.embedding.unwrap().vector.is_empty());
});
