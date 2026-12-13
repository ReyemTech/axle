//! Projects from the GitHub App, phase 2: listing an installation's repositories on a stub
//! GitHub and recording them (`service::forge_projects`).

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::delivery::github::credentials::PurposeTokens;
use axle::delivery::github::resolver::{Binding, CredentialResolver, FORGE};
use axle::domain::ProjectSource;
use axle::events::{Event, EventBus};
use axle::service::forge_projects::{ForgeProjectService, repo_key};
use axle::store::{AccountBinding, AccountStatus, ForgeAccountWrite, RepoSelection, Store};
use common::app_key::test_app;
use common::github_stub::{GithubStub, StubResponse};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::macros::datetime;

const T0: OffsetDateTime = datetime!(2026-12-12 9:00 UTC);
const REPOS: &str = "/installation/repositories?per_page=100&page=";

struct Fx {
    store: Arc<dyn Store>,
    stub: GithubStub,
    clock: Arc<TestClock>,
    svc: ForgeProjectService,
    bus: EventBus,
    host: String,
    _file: common::TempDb,
}

async fn fx() -> Fx {
    let (store, file) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let clock = Arc::new(TestClock::new(T0));
    let resolver = Arc::new(
        CredentialResolver::new(
            store.clone(),
            clock.clone(),
            stub.url.clone(),
            PurposeTokens {
                read: None,
                merge: None,
            },
            Some(test_app("123")),
            None,
            None,
        )
        .with_binding(Binding::Auto),
    );
    let host = resolver.host().to_string();
    let bus = EventBus::new(store.clone(), clock.clone());
    let svc =
        ForgeProjectService::new(store.clone(), clock.clone(), resolver).with_events(bus.clone());
    stub.on(
        "POST",
        "/app/installations/7/access_tokens",
        vec![StubResponse::json(
            201,
            json!({ "token": "ghs_7", "expires_at": "2099-01-01T00:00:00Z" }),
        )],
    );
    Fx {
        store,
        stub,
        clock,
        svc,
        bus,
        host,
        _file: file,
    }
}

/// The listing of `names`, each archived on the forge or not.
fn repos_archived(names: &[(i64, &str, bool)]) -> Value {
    let list: Vec<_> = names
        .iter()
        .map(|(id, n, archived)| json!({ "id": id, "full_name": n, "archived": archived }))
        .collect();
    json!({ "repositories": list })
}

fn repos(names: &[(i64, &str)]) -> Value {
    let list: Vec<_> = names
        .iter()
        .map(|(id, n)| json!({ "id": id, "full_name": n, "archived": false }))
        .collect();
    json!({ "repositories": list })
}

impl Fx {
    async fn bind(&self, selection: RepoSelection, status: AccountStatus) {
        self.store
            .upsert_forge_account(&ForgeAccountWrite {
                forge: FORGE,
                host: &self.host,
                external_id: "7",
                account_login: "acme",
                account_kind: "organization",
                app_id: "123",
                selection,
                repositories: &[],
                permissions: &json!({}),
                events: &[],
                status,
                binding: AccountBinding::Auto,
                now: T0,
            })
            .await
            .unwrap();
    }

    /// A `Link` header naming page `n` as the next one.
    fn next(&self, n: u32) -> String {
        format!("<{}{REPOS}{n}>; rel=\"next\"", self.stub.url)
    }

    fn page(&self, page: u32, responses: Vec<StubResponse>) {
        self.stub.on("GET", &format!("{REPOS}{page}"), responses);
    }

    async fn visible(&self, name: &str) -> Option<bool> {
        self.store
            .get_project_by_key(&repo_key(&self.host, name))
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("{name}: no project"))
            .app_visible
    }

    async fn reconcile(&self) -> axle::store::ForgeRepoSyncOutcome {
        self.clock.advance(time::Duration::minutes(1));
        self.svc.reconcile_installation("7").await.unwrap().unwrap()
    }
}

#[tokio::test]
async fn an_all_repositories_installation_is_listed_over_two_pages() {
    let f = fx().await;
    f.bind(RepoSelection::All, AccountStatus::Active).await;
    f.page(
        1,
        vec![
            StubResponse::ok(repos(&[(1, "Acme/Web"), (2, "acme/api")])).header("link", &f.next(2)),
        ],
    );
    f.page(2, vec![StubResponse::ok(repos(&[(3, "acme/docs")]))]);
    let out = f.reconcile().await;
    assert_eq!(out.created, 3);
    let web = f
        .store
        .get_project_by_key(&format!("{}/acme/web", f.host))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(web.display_name, "Web");
    assert_eq!(
        web.source,
        ProjectSource::GithubApp {
            account: "acme".into()
        }
    );
    assert_eq!(f.visible("acme/docs").await, Some(true));
    // Every page was read with the installation token.
    let reads: Vec<_> = f
        .stub
        .requests()
        .into_iter()
        .filter(|r| r.path_and_query.starts_with("/installation/repositories"))
        .collect();
    assert_eq!(reads.len(), 2);
    assert!(
        reads
            .iter()
            .all(|r| r.authorization.as_deref() == Some("Bearer ghs_7"))
    );
}

#[tokio::test]
async fn a_rate_limited_listing_marks_nothing_gone() {
    let f = fx().await;
    f.bind(RepoSelection::Selected, AccountStatus::Active).await;
    f.page(
        1,
        vec![StubResponse::ok(repos(&[(1, "acme/web")])).header("link", &f.next(2))],
    );
    f.page(
        2,
        vec![
            StubResponse::ok(repos(&[(2, "acme/api")])),
            StubResponse::rate_limited(1_900_000_000),
        ],
    );
    assert_eq!(f.reconcile().await.created, 2);
    // Page 2 is rate limited now: the listing is partial, api stays visible.
    let out = f.reconcile().await;
    assert_eq!((out.refreshed, out.gone), (1, 0));
    assert_eq!(f.visible("acme/api").await, Some(true));

    // A spent limit on a page with pages left stops the listing too.
    f.page(
        1,
        vec![
            StubResponse::ok(repos(&[(1, "acme/web")]))
                .header("link", &f.next(2))
                .header("x-ratelimit-remaining", "0"),
        ],
    );
    let out = f.reconcile().await;
    assert_eq!((out.refreshed, out.gone), (1, 0));
    assert_eq!(f.visible("acme/api").await, Some(true));
}

#[tokio::test]
async fn past_the_page_cap_the_listing_is_partial() {
    let f = fx().await;
    f.bind(RepoSelection::Selected, AccountStatus::Active).await;
    f.page(
        1,
        vec![StubResponse::ok(repos(&[(1, "acme/web"), (9, "acme/old")]))],
    );
    assert_eq!(f.reconcile().await.created, 2);
    // Page 1 points at page 30, which points past the cap (30 pages).
    f.page(
        1,
        vec![StubResponse::ok(repos(&[(1, "acme/web")])).header("link", &f.next(30))],
    );
    f.page(
        30,
        vec![StubResponse::ok(repos(&[(2, "acme/api")])).header("link", &f.next(31))],
    );
    let out = f.reconcile().await;
    assert_eq!((out.created, out.refreshed, out.gone), (1, 1, 0));
    assert_eq!(f.visible("acme/old").await, Some(true));
}

#[tokio::test]
async fn a_complete_listing_marks_the_unseen_gone() {
    let f = fx().await;
    f.bind(RepoSelection::Selected, AccountStatus::Active).await;
    f.page(
        1,
        vec![
            StubResponse::ok(repos(&[(1, "acme/web"), (2, "acme/api")])),
            StubResponse::ok(repos(&[(1, "acme/web")])),
        ],
    );
    assert_eq!(f.reconcile().await.created, 2);
    let out = f.reconcile().await;
    assert_eq!((out.refreshed, out.gone), (1, 1));
    assert_eq!(f.visible("acme/api").await, Some(false));
}

#[tokio::test]
async fn a_removed_installation_hides_all_its_repositories() {
    let f = fx().await;
    f.bind(RepoSelection::Selected, AccountStatus::Active).await;
    f.page(
        1,
        vec![StubResponse::ok(repos(&[(1, "acme/web"), (2, "acme/api")]))],
    );
    assert_eq!(f.reconcile().await.created, 2);
    // GitHub no longer knows the installation: minting its token is a 404.
    f.stub.on(
        "POST",
        "/app/installations/7/access_tokens",
        vec![StubResponse::status(404)],
    );
    assert_eq!(f.reconcile().await.gone, 2);
    assert_eq!(f.visible("acme/web").await, Some(false));

    // An account already marked removed is recorded without asking GitHub.
    f.bind(RepoSelection::Selected, AccountStatus::Removed)
        .await;
    let before = f.stub.requests().len();
    assert_eq!(f.reconcile().await.gone, 0);
    assert_eq!(f.stub.requests().len(), before);
    assert_eq!(f.store.list_projects().await.unwrap().len(), 2);
}

#[tokio::test]
async fn a_failed_first_page_is_an_error_and_changes_nothing() {
    let f = fx().await;
    f.bind(RepoSelection::Selected, AccountStatus::Active).await;
    f.page(
        1,
        vec![
            StubResponse::ok(repos(&[(1, "acme/web")])),
            StubResponse::status(502),
        ],
    );
    assert_eq!(f.reconcile().await.created, 1);
    f.clock.advance(time::Duration::minutes(1));
    assert!(f.svc.reconcile_installation("7").await.is_err());
    assert_eq!(f.visible("acme/web").await, Some(true));
    // An installation not bound to this scope is not listed.
    assert!(f.svc.reconcile_installation("8").await.unwrap().is_none());
}

#[tokio::test]
async fn a_rate_limited_token_request_hides_nothing() {
    let f = fx().await;
    f.bind(RepoSelection::Selected, AccountStatus::Active).await;
    f.page(1, vec![StubResponse::ok(repos(&[(1, "acme/web")]))]);
    assert_eq!(f.reconcile().await.created, 1);
    for limited in [
        StubResponse::rate_limited(1_900_000_000),
        StubResponse::retry_after(60),
        StubResponse::json(
            403,
            json!({ "message": "You have exceeded a secondary rate limit." }),
        ),
    ] {
        f.stub
            .on("POST", "/app/installations/7/access_tokens", vec![limited]);
        f.clock.advance(time::Duration::minutes(1));
        assert!(f.svc.reconcile_installation("7").await.is_err());
        assert_eq!(f.visible("acme/web").await, Some(true));
    }
    // A plain 403 is a suspension: the installation grants nothing now.
    f.stub.on(
        "POST",
        "/app/installations/7/access_tokens",
        vec![StubResponse::json(
            403,
            json!({ "message": "This installation has been suspended" }),
        )],
    );
    assert_eq!(f.reconcile().await.gone, 1);
}

// A listing that creates, links, loses or brings back projects publishes `ProjectsChanged`
// (the UI re-reads its pickers); one that only refreshes links publishes nothing.
#[tokio::test]
async fn a_listing_that_changes_projects_publishes_projects_changed() {
    let f = fx().await;
    f.bind(RepoSelection::All, AccountStatus::Active).await;
    let mut rx = f.bus.subscribe();
    f.page(
        1,
        vec![
            StubResponse::ok(repos(&[(1, "acme/web"), (2, "acme/api")])),
            StubResponse::ok(repos(&[(1, "acme/web"), (2, "acme/api")])),
            StubResponse::ok(repos(&[(1, "acme/web")])),
        ],
    );
    f.reconcile().await;
    assert_eq!(
        rx.try_recv().unwrap(),
        Event::ProjectsChanged { changed: 2 }
    );
    f.reconcile().await;
    assert!(rx.try_recv().is_err(), "a refresh changes no list");
    f.reconcile().await;
    assert_eq!(
        rx.try_recv().unwrap(),
        Event::ProjectsChanged { changed: 1 }
    );

    // Hiding goes through the service function, which publishes too.
    let web = f
        .store
        .get_project_by_key(&repo_key(&f.host, "acme/web"))
        .await
        .unwrap()
        .unwrap();
    axle::service::forge_projects::set_project_hidden(&*f.store, &f.bus, web.id, true, T0)
        .await
        .unwrap();
    assert_eq!(
        rx.try_recv().unwrap(),
        Event::ProjectsChanged { changed: 1 }
    );
    assert!(
        f.store
            .get_project(web.id)
            .await
            .unwrap()
            .unwrap()
            .hidden_at
            .is_some()
    );
}

// Archiving or unarchiving a visible repository on GitHub changes the Projects page's
// Archived filter, so the listing that sees it publishes `ProjectsChanged`; a refresh that
// changes nothing does not.
#[tokio::test]
async fn an_archive_flip_publishes_projects_changed() {
    let f = fx().await;
    f.bind(RepoSelection::All, AccountStatus::Active).await;
    let mut rx = f.bus.subscribe();
    f.page(
        1,
        vec![
            StubResponse::ok(repos_archived(&[(1, "acme/web", false)])),
            StubResponse::ok(repos_archived(&[(1, "acme/web", false)])),
            StubResponse::ok(repos_archived(&[(1, "acme/web", true)])),
            StubResponse::ok(repos_archived(&[(1, "acme/web", false)])),
        ],
    );
    f.reconcile().await;
    assert_eq!(
        rx.try_recv().unwrap(),
        Event::ProjectsChanged { changed: 1 }
    );
    let same = f.reconcile().await;
    assert_eq!((same.refreshed, same.archived_changed), (1, 0));
    assert!(rx.try_recv().is_err(), "a no-op refresh publishes nothing");
    let archived = f.reconcile().await;
    assert_eq!((archived.refreshed, archived.archived_changed), (1, 1));
    assert_eq!(
        rx.try_recv().unwrap(),
        Event::ProjectsChanged { changed: 1 }
    );
    f.reconcile().await;
    assert_eq!(
        rx.try_recv().unwrap(),
        Event::ProjectsChanged { changed: 1 },
        "unarchiving publishes too"
    );
}
