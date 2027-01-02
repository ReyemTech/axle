//! Tokens (cleanup 2/2): the Machine tokens and GitHub tokens sections, GitHub's
//! credentials (moved from Settings), the "Create a … token on GitHub" links, and the
//! Needs-you hint that points here.

use super::*;
use crate::github_stub::{GithubStub, StubResponse};
use axle::clock::Clock;
use axle::domain::ProjectDelivery;
use axle::settings::SettingScope;
use serde_json::json;

const READ_TOKEN: &str = "ghp_storedReadSecretABCD";
const WRITE_TOKEN: &str = "ghp_storedWriteSecretWXYZ";
const ENV_READ: &str = "ghp_envReadSecretQRST";
const ENV_MERGE: &str = "ghp_envMergeSecretLMNO";

/// An app whose GitHub API is `stub`, with `AXL_SECRET_KEY`, the env tokens in `env`,
/// and one project on `acme/web`.
pub(super) async fn gh_app(stub: &GithubStub, env: &[(&'static str, &'static str)]) -> App {
    let url = stub.url.clone();
    let env = env.to_vec();
    let app = app_with(move |c| {
        *c = ServerConfig::from_lookup(|k| {
            if let Some((_, v)) = env.iter().find(|(n, _)| *n == k) {
                return Some(v.to_string());
            }
            match k {
                "DATABASE_URL" => Some("sqlite::memory:".into()),
                // The classic pages under test.
                "AXL_UI_REACT" => Some("off".into()),
                "AXL_ADMIN_SECRET" => Some(SECRET.into()),
                "AXL_GITHUB_API_URL" => Some(url.clone()),
                "AXL_SECRET_KEY" => Some(
                    "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=".into(), // 32 × 0x07
                ),
                _ => None,
            }
        })
        .unwrap();
    })
    .await;
    let now = app.clock.now();
    let p = app
        .state
        .store
        .upsert_project("github.com/acme/web", "acme/web", now)
        .await
        .unwrap();
    app.state
        .store
        .set_project_delivery(&ProjectDelivery::defaults(&p, now), None, None)
        .await
        .unwrap();
    app
}

/// `GET /user` answers `mario`; `acme/web` reads fine except checks.
fn github_ok(stub: &GithubStub) {
    stub.on(
        "GET",
        "/user",
        vec![StubResponse::ok(json!({ "login": "mario" }))],
    );
    stub.get(
        "/repos/acme/web",
        vec![StubResponse::ok(json!({ "default_branch": "main" }))],
    );
    for p in [
        "pulls?per_page=1",
        "commits?per_page=1",
        "commits/main/status",
    ] {
        stub.get(
            &format!("/repos/acme/web/{p}"),
            vec![StubResponse::ok(json!([]))],
        );
    }
    stub.get(
        "/repos/acme/web/deployments?per_page=1",
        vec![
            StubResponse::json(403, json!({}))
                .header("x-accepted-github-permissions", "deployments=read"),
        ],
    );
}

async fn add(app: &App, cookie: &str, csrf: &str, role: &str, pat: &str, hx: bool) -> Page {
    let body = form(csrf, &[("role", role), ("pat", pat)]);
    let mut req = Request::post("/ui/settings/github/tokens")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, cookie);
    if hx {
        req = req.header("HX-Request", "true");
    }
    app.send(req.body(Body::from(body)).unwrap()).await
}

fn no_secret(page: &Page, secrets: &[&str]) {
    for s in secrets {
        assert!(!page.body.contains(s), "the token leaked into the page");
    }
}

#[tokio::test]
async fn the_section_lists_stored_and_env_credentials_by_their_last_four() {
    let stub = GithubStub::start().await;
    github_ok(&stub);
    let app = gh_app(
        &stub,
        &[
            ("AXL_GITHUB_TOKEN", ENV_READ),
            ("AXL_GITHUB_MERGE_TOKEN", ENV_MERGE),
        ],
    )
    .await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let r = add(&app, &cookie, &csrf, "write", WRITE_TOKEN, true).await;
    assert_eq!(r.status, StatusCode::OK);
    let page = app.get("/ui/tokens", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    let titles = select_texts(&page, "#github-credentials li.cred .row-title");
    assert_eq!(
        titles,
        ["Write (merge) token", "Read token", "Write (merge) token"]
    );
    assert_eq!(
        select_texts(&page, "#github-credentials .cred-last4"),
        ["WXYZ", "QRST", "LMNO"]
    );
    let origins = select_texts(&page, "#github-credentials .cred-origin");
    assert!(origins[0].starts_with("Stored in Axle"));
    assert_eq!(
        origins[1],
        "Set by the server's environment (AXL_GITHUB_TOKEN); change it there."
    );
    assert_eq!(
        origins[2],
        "Set by the server's environment (AXL_GITHUB_MERGE_TOKEN); change it there."
    );
    // The stored one: its login, last check and per-repo result; removable.
    let stored = "#github-credentials li.cred[data-origin=stored]";
    assert_eq!(
        select_texts(&page, &format!("{stored} .cred-login")),
        ["mario"]
    );
    let repos = select_texts(&page, &format!("{stored} .cred-repos li"));
    assert_eq!(repos.len(), 1);
    assert!(repos[0].starts_with("acme/web:"));
    assert!(
        select_texts(&page, &format!("{stored} time"))
            .iter()
            .any(|t| !t.is_empty()),
        "the last check's time"
    );
    assert_eq!(
        page.attrs(&format!("{stored} dialog form"), "action"),
        [format!(
            "/ui/settings/github/credentials/{}/remove",
            app.state.store.list_forge_credentials().await.unwrap()[0].id
        )]
    );
    // The env merge token is shadowed by the stored one; env rows cannot be removed.
    let env_uses = select_texts(
        &page,
        "#github-credentials li[id=github-env-merge] .cred-uses li",
    );
    assert_eq!(
        env_uses,
        ["Not used while a stored write (merge) token is set"]
    );
    assert!(
        page.attrs(
            "#github-credentials li.cred[data-origin=env] form",
            "action"
        )
        .is_empty()
    );
    // The page's lede links to the section.
    assert!(
        page.attrs(".page-head a", "href")
            .contains(&"#github-credentials".to_string())
    );
    no_secret(&page, &[WRITE_TOKEN, ENV_READ, ENV_MERGE]);
}

#[tokio::test]
async fn adding_a_token_that_passes_its_check_stores_it_and_shows_the_login() {
    let stub = GithubStub::start().await;
    github_ok(&stub);
    let app = gh_app(&stub, &[]).await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    // With htmx: the section comes back, with the result and an empty field.
    let r = add(
        &app,
        &cookie,
        &csrf,
        "read",
        &format!(" {READ_TOKEN} "),
        true,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(
        select_texts(&r, ".cred-result[data-stored=yes] .cred-login"),
        ["mario"]
    );
    assert!(select_texts(&r, ".cred-result .cred-repos li")[0].contains("acme/web"));
    assert_eq!(r.attrs("input[name=pat]", "type"), ["password"]);
    assert_eq!(r.attrs("input[name=pat]", "autocomplete"), ["off"]);
    assert!(r.attrs("input[name=pat]", "value").is_empty());
    no_secret(&r, &[READ_TOKEN]);
    let stored = app.state.store.list_forge_credentials().await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].last4.as_deref(), Some("ABCD"));
    assert_eq!(stored[0].account_login.as_deref(), Some("mario"));
    // Without script: the whole Tokens page, with the result; replacing the token.
    let r = add(&app, &cookie, &csrf, "read", "ghp_replacementREAD", false).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.contains("<title>"));
    assert!(
        select_texts(&r, ".cred-result[data-stored=yes] .cred-result-head")[0]
            .contains("ending READ")
    );
    no_secret(&r, &["ghp_replacementREAD"]);
    let stored = app.state.store.list_forge_credentials().await.unwrap();
    assert_eq!(stored.len(), 1, "a token replaces its role's token");
    assert_eq!(stored[0].last4.as_deref(), Some("READ"));
}

#[tokio::test]
async fn a_failing_check_stores_nothing_and_says_why() {
    let stub = GithubStub::start().await;
    stub.on("GET", "/user", vec![StubResponse::json(401, json!({}))]);
    let app = gh_app(&stub, &[]).await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let r = add(&app, &cookie, &csrf, "write", WRITE_TOKEN, true).await;
    assert_eq!(r.status, StatusCode::OK);
    let note = select_texts(&r, ".cred-result[data-stored=no] .cred-note");
    assert_eq!(
        note,
        ["GitHub rejected the token: it is mistyped, expired or revoked."]
    );
    no_secret(&r, &[WRITE_TOKEN]);
    assert!(
        app.state
            .store
            .list_forge_credentials()
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn remove_revokes_and_warns_about_the_review_fallback() {
    let stub = GithubStub::start().await;
    github_ok(&stub);
    let app = gh_app(&stub, &[]).await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    assert_eq!(
        add(&app, &cookie, &csrf, "write", WRITE_TOKEN, true)
            .await
            .status,
        StatusCode::OK
    );
    axle::service::settings::set(
        &*app.state.store,
        app.clock.now(),
        SettingScope::User,
        "review.request_as",
        &json!("pat"),
    )
    .await
    .unwrap();
    let page = app.get("/ui/tokens", Some(&cookie)).await;
    let consequence = select_texts(&page, "#github-credentials dialog .dialog-consequence");
    assert_eq!(consequence.len(), 1);
    assert!(consequence[0].contains("review requests will then be posted with the GitHub App"),);
    let id = app.state.store.list_forge_credentials().await.unwrap()[0].id;
    // Without the CSRF token: refused, nothing revoked.
    let r = app
        .post_form(
            &format!("/ui/settings/github/credentials/{id}/remove"),
            Some(&cookie),
            "",
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(
        app.state
            .store
            .list_forge_credentials()
            .await
            .unwrap()
            .len(),
        1
    );
    let r = app
        .post_form(
            &format!("/ui/settings/github/credentials/{id}/remove"),
            Some(&cookie),
            &form(&csrf, &[]),
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(r.location.as_deref(), Some("/ui/tokens#github-credentials"));
    assert!(
        app.state
            .store
            .list_forge_credentials()
            .await
            .unwrap()
            .is_empty()
    );
    let page = app.get("/ui/tokens", Some(&cookie)).await;
    assert!(
        select_texts(&page, "#github-credentials .notice")
            .iter()
            .any(|t| t.contains("review requests are posted with the GitHub App")),
    );
    // Removing it again: not found.
    let r = app
        .post_form(
            &format!("/ui/settings/github/credentials/{id}/remove"),
            Some(&cookie),
            &form(&csrf, &[]),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn adding_without_csrf_is_refused_and_sends_nothing() {
    let stub = GithubStub::start().await;
    github_ok(&stub);
    let app = gh_app(&stub, &[]).await;
    let cookie = app.login().await;
    let r = app
        .post_form(
            "/ui/settings/github/tokens",
            Some(&cookie),
            &format!("role=read&pat={READ_TOKEN}"),
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    no_secret(&r, &[READ_TOKEN]);
    assert!(stub.requests().is_empty(), "nothing sent to GitHub");
    assert!(
        app.state
            .store
            .list_forge_credentials()
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn without_a_secret_key_the_form_is_replaced_by_how_to_enable_it() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/tokens", Some(&cookie)).await;
    assert!(
        page.attrs("#github-credentials input[name=pat]", "name")
            .is_empty()
    );
    assert!(select_texts(&page, "#github-credentials .cred-no-key")[0].contains("AXL_SECRET_KEY"));
    let csrf = csrf_for(&app, &cookie).await;
    let r = add(&app, &cookie, &csrf, "read", READ_TOKEN, true).await;
    assert!(
        select_texts(&r, ".cred-result[data-stored=no] .cred-note")[0].contains("AXL_SECRET_KEY")
    );
    no_secret(&r, &[READ_TOKEN]);
}

#[tokio::test]
async fn a_token_stored_for_another_host_is_listed_apart_and_not_counted() {
    use axle::store::{CredentialPurpose, ForgeCredentialKind, NewForgeCredential};
    let stub = GithubStub::start().await;
    let url = stub.url.clone();
    let app = app_with(move |c| {
        *c = ServerConfig::from_lookup(|k| match k {
            // These tests read the classic pages.
            "AXL_UI_REACT" => Some("off".into()),
            "DATABASE_URL" => Some("sqlite::memory:".into()),
            "AXL_ADMIN_SECRET" => Some(SECRET.into()),
            "AXL_GITHUB_API_URL" => Some(url.clone()),
            "AXL_SECRET_KEY" => Some("BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=".into()),
            "AXL_GITHUB_MERGE_TOKEN" => Some("ghp_envMergeSecretLMNO".into()),
            _ => None,
        })
        .unwrap();
    })
    .await;
    // A write token stored while the server talked to another GitHub.
    let old = app
        .state
        .store
        .put_forge_credential(&NewForgeCredential {
            forge: "github",
            host: "ghe.example.com",
            kind: ForgeCredentialKind::Pat,
            purpose: CredentialPurpose::Merge,
            sealed: "sealed-elsewhere",
            key_id: "k1",
            last4: Some("OLD4"),
            account_login: Some("mario-ghe"),
            permissions: None,
            expires_at: None,
            created_by: "owner",
            now: app.clock.now(),
        })
        .await
        .unwrap();
    axle::service::settings::set(
        &*app.state.store,
        app.clock.now(),
        SettingScope::User,
        "review.request_as",
        &json!("pat"),
    )
    .await
    .unwrap();
    let cookie = app.login().await;
    let page = app.get("/ui/tokens", Some(&cookie)).await;
    // The current list has only the env merge token, and it is in use.
    assert_eq!(
        select_texts(
            &page,
            "#github-credentials .cred-list:not(.cred-others) .cred-last4"
        ),
        ["LMNO"]
    );
    let uses = select_texts(
        &page,
        "#github-credentials li[id=github-env-merge] .cred-uses li",
    );
    assert!(uses[0].starts_with("Writing and merging"));
    // The other host's token is apart, names its host, and can be removed.
    assert_eq!(
        select_texts(&page, "#github-credentials-other"),
        ["Other hosts (not used)"]
    );
    let other = format!(
        "#github-credentials .cred-others li[id=github-cred-{}]",
        old.id
    );
    assert_eq!(
        select_texts(&page, &format!("{other} .cred-last4")),
        ["OLD4"]
    );
    assert!(select_texts(&page, &format!("{other} .cred-origin"))[0].contains("ghe.example.com"));
    assert_eq!(
        page.attrs(&format!("{other} dialog form"), "action"),
        [format!("/ui/settings/github/credentials/{}/remove", old.id)]
    );
    // The env merge token, not the other host's token, serves review requests: no warning.
    assert!(
        select_texts(&page, "#github-credentials .notice").is_empty(),
        "the env merge token still serves review requests"
    );
    let csrf = csrf_for(&app, &cookie).await;
    let r = app
        .post_form(
            &format!("/ui/settings/github/credentials/{}/remove", old.id),
            Some(&cookie),
            &form(&csrf, &[]),
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(
        app.state
            .store
            .list_forge_credentials()
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn the_tokens_page_has_machine_and_github_sections_and_no_fleet_section() {
    let stub = GithubStub::start().await;
    let app = gh_app(&stub, &[]).await;
    let cookie = app.login().await;
    let page = app.get("/ui/tokens", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    let h2 = select_texts(&page, "main h2");
    assert!(h2.iter().any(|h| h == "Machine tokens"), "{h2:?}");
    assert!(h2.iter().any(|h| h.starts_with("GitHub tokens")), "{h2:?}");
    assert!(!h2.iter().any(|h| h.contains("Fleet")), "{h2:?}");
    // Each section says what its tokens are for, and the machine section keeps its parts.
    assert!(!select_texts(&page, "#machine-tokens > .settings-scope").is_empty());
    assert!(!select_texts(&page, "#github-credentials > .settings-scope").is_empty());
    assert_eq!(
        select_texts(&page, "#machine-tokens h3"),
        ["Connect a machine", "Waiting to connect", "Active tokens"]
    );
    assert_eq!(
        page.attrs("#github-credentials input[name=pat]", "type"),
        ["password"]
    );
}

#[tokio::test]
async fn the_github_section_links_to_github_token_forms_in_a_new_tab() {
    let stub = GithubStub::start().await;
    let app = gh_app(&stub, &[]).await;
    let cookie = app.login().await;
    let page = app.get("/ui/tokens", Some(&cookie)).await;
    let links = "#github-credentials .cred-create-links";
    let hrefs = page.attrs(&format!("{links} a.button-like"), "href");
    assert_eq!(hrefs.len(), 2, "{hrefs:?}");
    // The stub stands in for the API (no /api/v3), so the web address is its own origin.
    let web = stub.url.trim_end_matches('/');
    assert!(
        hrefs[0].starts_with(&format!("{web}/settings/personal-access-tokens/new?")),
        "{}",
        hrefs[0]
    );
    for want in [
        "name=Axle+read",
        "expires_in=90",
        "pull_requests=read",
        "contents=read",
    ] {
        assert!(hrefs[0].contains(want), "{want} missing from {}", hrefs[0]);
    }
    for want in ["name=Axle+write", "contents=write", "pull_requests=write"] {
        assert!(hrefs[1].contains(want), "{want} missing from {}", hrefs[1]);
    }
    assert_eq!(
        select_texts(&page, &format!("{links} a.button-like")),
        [
            "Create a read token on GitHub",
            "Create a write token on GitHub"
        ]
    );
    let classic = page.attrs(&format!("{links} a.cred-classic"), "href");
    assert_eq!(classic.len(), 2);
    assert!(classic[0].starts_with(&format!("{web}/settings/tokens/new?")));
    assert!(classic[0].contains("scopes=repo"));
    // Every one opens a new tab without handing GitHub the opener or the referrer.
    let all = format!("{links} a");
    assert_eq!(page.attrs(&all, "target"), ["_blank"; 4]);
    for rel in page.attrs(&all, "rel") {
        assert!(rel.split(' ').any(|r| r == "noopener"), "{rel}");
        assert!(rel.split(' ').any(|r| r == "noreferrer"), "{rel}");
    }
    let why = select_texts(&page, &format!("{links} li[data-role=write] .setting-help"));
    assert!(why[0].contains("review.request_as = pat"), "{why:?}");
}

#[tokio::test]
async fn without_a_secret_key_the_github_section_says_tokens_cannot_be_stored() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/tokens", Some(&cookie)).await;
    let note = select_texts(&page, "#github-credentials .cred-no-key");
    assert_eq!(note.len(), 1);
    assert!(
        note[0].starts_with("GitHub tokens can't be stored here"),
        "{note:?}"
    );
    assert!(select_texts(&page, "#github-credentials .cred-create").is_empty());
}

/// Pairs a phone on the tokens page: the response shows a QR (the pairing link, never a
/// token) and the code once. Redeemed twice, the code mints one `device` token, then reads
/// as invalid; the device is listed under Devices and revoked from there.
#[tokio::test]
async fn pair_a_phone_mints_one_device_token() {
    use axle::domain::{OperatorRole, TokenKind};
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;

    let page = app
        .post_form(
            "/ui/tokens/pair",
            Some(&cookie),
            &form(&csrf, &[("label", "my phone")]),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let code = select_texts(&page, "#pair-code")
        .pop()
        .expect("the pairing code");
    let link = select_texts(&page, "#pair-link").pop().expect("the link");
    assert_eq!(
        link,
        format!(
            "axle://pair?url=http%3A%2F%2F127.0.0.1%3A7420&code={}",
            code
        )
    );
    assert!(!page.attrs("#pair-result figure svg path", "d").is_empty());
    assert!(page.text().contains("5 minutes"), "{}", page.text());
    assert!(!page.body.contains("axl_"), "no token on the page");

    let redeem = || async {
        let res = app
            .router
            .clone()
            .oneshot(
                Request::post("/v1/enroll")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "code": code, "host": "pixel", "purpose": "operator" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
        )
    };
    let (status, first) = redeem().await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let token = first["token"].as_str().unwrap();
    let verified = app
        .state
        .auth
        .verify_scoped(token, app.clock.now())
        .await
        .unwrap()
        .expect("a live token");
    assert_eq!(verified.kind, TokenKind::Operator);
    assert_eq!(verified.role, Some(OperatorRole::Device));
    let (status, second) = redeem().await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{second}");
    assert_eq!(second["error"], "invalid or expired code");

    // The page never shows the code again; the device is listed, not as a machine.
    let tokens = app.get("/ui/tokens", Some(&cookie)).await;
    assert!(!tokens.body.contains(&code), "{}", tokens.body);
    assert_eq!(
        select_texts(&tokens, "#device-list .row-title"),
        vec!["my phone (pixel)".to_string()]
    );
    assert!(select_texts(&tokens, "#machine-tokens .rows .row-title").is_empty());

    // Revoked from the list, it is refused from its next request on.
    let revoke = format!("/ui/tokens/{}/revoke", verified.id);
    assert_eq!(
        tokens
            .attrs(&format!("form[action='{revoke}']"), "action")
            .len(),
        1
    );
    let done = app
        .post_form(&revoke, Some(&cookie), &form(&csrf, &[]))
        .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert!(
        app.state
            .auth
            .verify_scoped(token, app.clock.now())
            .await
            .unwrap()
            .is_none()
    );
    let tokens = app.get("/ui/tokens", Some(&cookie)).await;
    assert!(select_texts(&tokens, "#device-list .row-title").is_empty());
}

/// A device name is required: the form answers 422 and issues nothing.
#[tokio::test]
async fn pair_a_phone_needs_a_name() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let page = app
        .post_form(
            "/ui/tokens/pair",
            Some(&cookie),
            &form(&csrf, &[("label", " ")]),
        )
        .await;
    assert_eq!(
        page.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        page.body
    );
    assert!(select_texts(&page, "#pair-code").is_empty());
    assert!(page.text().contains("Name the device"), "{}", page.text());
}
