//! Config-file sources that follow a ref: an update PR in the file's repo when the ref moves,
//! one per entry, against a stubbed GitHub, with identical results in both stores.
use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::delivery::engine::github::transport::Transport;
use axle::delivery::github::app::AppClient;
use axle::delivery::github::credentials::{
    CredentialError, GithubCredentials, Resolved, SecretToken, TokenPurpose,
};
use axle::delivery::links::RepoRef;
use axle::service::config_files::{FetchedFile, apply, decide};
use axle::service::skills::file_entries;
use axle::service::sources::bumps::{
    BumpBoard, BumpState, branch_prefix, label, look_up, poll_bumps,
};
use axle::store::{ConfigBindingWrite, Store};
use base64::Engine;
use common::github_stub::{GithubStub, StubResponse};
use futures_util::future::BoxFuture;
use serde_json::json;
use time::macros::datetime;

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const C: &str = "cccccccccccccccccccccccccccccccccccccccc";
const WS: &str = "acme/workspace";
const PULLS: &str = "/repos/acme/workspace/pulls?state=open&per_page=100";

/// The pull requests in `state` from the bump branch at `head`.
fn at(state: &str, head: &str) -> String {
    format!(
        "/repos/acme/workspace/pulls?state={state}&head=acme:{}",
        branch(head)
    )
}

/// The bump branch of the workspace file's `obra/superpowers` entry at `head`.
fn branch(head: &str) -> String {
    format!(
        "{}{}",
        branch_prefix("obra/superpowers", "axle.toml", "main"),
        &head[..12]
    )
}

struct NoCredentials;

#[async_trait::async_trait]
impl GithubCredentials for NoCredentials {
    async fn token_for(
        &self,
        _repo: &RepoRef,
        _purpose: TokenPurpose,
    ) -> Result<Option<SecretToken>, CredentialError> {
        Ok(None)
    }

    async fn resolve(
        &self,
        _repo: &RepoRef,
        _purpose: TokenPurpose,
    ) -> Result<Option<Resolved>, CredentialError> {
        Ok(None)
    }
}

fn now() -> time::OffsetDateTime {
    datetime!(2026-12-27 12:00 UTC)
}

fn file(with_ref: bool) -> String {
    let reference = if with_ref {
        "ref = \"main\"   # follow it\n"
    } else {
        ""
    };
    format!(
        "version = 1\n# Agent context\n\n[[sources]]\nrepo = \"obra/superpowers\"\nrev = \"{A}\"  # served\n{reference}mode = \"serve\"\napplies_to = \"all\"\n"
    )
}

/// Binds `acme/workspace@main` and applies (and approves) `text` as its `axle.toml`.
async fn workspace(store: &dyn Store, text: &str) {
    store
        .put_config_binding(&ConfigBindingWrite {
            repo_id: 1,
            repo: WS.into(),
            branch: "main".into(),
            trust_merges: true,
            now: now(),
        })
        .await
        .unwrap();
    apply(
        store,
        now(),
        &FetchedFile {
            project: None,
            commit: "c1",
            blob_sha: "c1",
            text,
            trusted: true,
            fence: None,
        },
    )
    .await
    .unwrap();
    for c in store.open_pending_changes().await.unwrap() {
        decide(store, now(), c.id, true, "owner")
            .await
            .unwrap()
            .unwrap();
    }
}

/// The stub's GitHub: `obra/superpowers@main` names `head`, and the workspace repo's
/// `axle.toml` at `main` is `text`, writable.
fn github(stub: &GithubStub, head: &str, text: &str) {
    stub.get(
        "/repos/obra/superpowers/commits?per_page=1&sha=main",
        vec![StubResponse::ok(json!([{ "sha": head }]))],
    );
    let content = base64::engine::general_purpose::STANDARD.encode(text);
    stub.get(
        "/repos/acme/workspace/contents/axle.toml?ref=main",
        vec![StubResponse::ok(json!({
            "type": "file", "encoding": "base64", "sha": "blob1",
            "size": text.len(), "content": content
        }))],
    );
    stub.get(
        "/repos/acme/workspace/git/ref/heads/main",
        vec![StubResponse::ok(
            json!({ "object": { "sha": "d".repeat(40) } }),
        )],
    );
    stub.on(
        "POST",
        "/repos/acme/workspace/git/refs",
        vec![StubResponse::json(201, json!({}))],
    );
    stub.on(
        "PUT",
        "/repos/acme/workspace/contents/axle.toml",
        vec![StubResponse::ok(json!({}))],
    );
    stub.get(&at("open", head), vec![StubResponse::ok(json!([]))]);
    stub.get(&at("closed", head), vec![StubResponse::ok(json!([]))]);
    stub.get(PULLS, vec![StubResponse::ok(json!([]))]);
}

fn pr(number: u64, short: &str) -> serde_json::Value {
    json!({
        "number": number,
        "html_url": format!("https://github.com/acme/workspace/pull/{number}"),
        "head": { "ref": format!("{}{short}", branch_prefix("obra/superpowers", "axle.toml", "main")), "repo": { "full_name": WS } },
        "base": { "ref": "main" }
    })
}

fn writer(
    can: bool,
) -> impl Fn(RepoRef) -> BoxFuture<'static, Result<Option<SecretToken>, CredentialError>> + Send + Sync
{
    move |_| Box::pin(async move { Ok(can.then(|| SecretToken::new("write".into()))) })
}

async fn poll(store: &dyn Store, stub: &GithubStub, can_write: bool, board: &BumpBoard) {
    let transport = Transport::new(
        stub.url.clone(),
        Arc::new(NoCredentials),
        Arc::new(TestClock::new(now())),
        4,
        Some(60),
    );
    poll_bumps(
        store,
        &transport,
        &AppClient::new(stub.url.clone()),
        &writer(can_write),
        board,
    )
    .await;
}

/// What a replica that does not poll reads from the stub.
async fn look(store: &dyn Store, stub: &GithubStub, board: &BumpBoard) {
    look_up(
        store,
        &AppClient::new(stub.url.clone()),
        &writer(true),
        board,
    )
    .await;
}

fn sent(stub: &GithubStub, method: &str, path: &str) -> Vec<String> {
    stub.requests()
        .into_iter()
        .filter(|r| r.method == method && r.path_and_query == path)
        .map(|r| r.body)
        .collect()
}

async fn row(store: &dyn Store) -> axle::store::AgentSource {
    let live = store.live_config_snapshots().await.unwrap();
    file_entries(&live, None).remove(0)
}

store_matrix!(
    a_moved_ref_opens_one_bump_pr_and_a_newer_head_replaces_it,
    |store: Arc<dyn Store>| async move {
        let s = store.as_ref();
        let text = file(true);
        workspace(s, &text).await;
        let stub = GithubStub::start().await;
        github(&stub, B, &text);
        stub.get(
            &at("open", B),
            vec![
                StubResponse::ok(json!([])),
                StubResponse::ok(json!([pr(7, &B[..12])])),
            ],
        );
        stub.on(
            "POST",
            "/repos/acme/workspace/pulls",
            vec![
                StubResponse::json(
                    201,
                    json!({ "number": 7, "html_url": "https://github.com/acme/workspace/pull/7" }),
                ),
                StubResponse::json(
                    201,
                    json!({ "number": 8, "html_url": "https://github.com/acme/workspace/pull/8" }),
                ),
            ],
        );
        stub.on(
            "PATCH",
            "/repos/acme/workspace/pulls/7",
            vec![StubResponse::ok(json!({}))],
        );
        stub.on(
            "DELETE",
            &format!("/repos/acme/workspace/git/refs/heads/{}", branch(B)),
            vec![StubResponse::status(204)],
        );
        let board = BumpBoard::default();

        poll(s, &stub, true, &board).await;
        let refs = sent(&stub, "POST", "/repos/acme/workspace/git/refs");
        assert_eq!(refs.len(), 1);
        assert!(refs[0].contains(&format!("refs/heads/{}", branch(B))));
        let commits = sent(&stub, "PUT", "/repos/acme/workspace/contents/axle.toml");
        assert_eq!(commits.len(), 1);
        let body: serde_json::Value = serde_json::from_str(&commits[0]).unwrap();
        assert_eq!(body["sha"], "blob1");
        let written = String::from_utf8(
            base64::engine::general_purpose::STANDARD
                .decode(body["content"].as_str().unwrap())
                .unwrap(),
        )
        .unwrap();
        // Exactly one line changed: the entry's `rev`, its comment kept.
        let changed: Vec<_> = text
            .lines()
            .zip(written.lines())
            .filter(|(a, b)| a != b)
            .collect();
        assert_eq!(
            changed,
            vec![(
                format!("rev = \"{A}\"  # served").as_str(),
                format!("rev = \"{B}\"  # served").as_str(),
            )]
        );
        assert_eq!(text.lines().count(), written.lines().count());
        let pulls = sent(&stub, "POST", "/repos/acme/workspace/pulls");
        let pull: serde_json::Value = serde_json::from_str(&pulls[0]).unwrap();
        assert_eq!(
            pull["title"],
            "chore(axle): bump obra/superpowers to bbbbbbbbbbbb"
        );
        assert_eq!(pull["base"], "main");
        assert!(
            pull["body"]
                .as_str()
                .unwrap()
                .contains(&format!("/obra/superpowers/compare/{A}...{B}"))
        );
        assert_eq!(
            label(&row(s).await, &board).as_deref(),
            Some("follows main, update PR #7 open")
        );

        // The same head again: the open PR is kept, nothing is written.
        poll(s, &stub, true, &board).await;
        assert_eq!(sent(&stub, "POST", "/repos/acme/workspace/pulls").len(), 1);
        assert_eq!(
            sent(&stub, "PUT", "/repos/acme/workspace/contents/axle.toml").len(),
            1
        );

        // A newer head: a new PR opens, then the old one is closed and its branch deleted.
        github(&stub, C, &text);
        stub.get(PULLS, vec![StubResponse::ok(json!([pr(7, &B[..12])]))]);
        poll(s, &stub, true, &board).await;
        assert_eq!(
            sent(&stub, "PATCH", "/repos/acme/workspace/pulls/7").len(),
            1
        );
        assert_eq!(
            sent(
                &stub,
                "DELETE",
                &format!("/repos/acme/workspace/git/refs/heads/{}", branch(B))
            )
            .len(),
            // The first poll cleared a stray branch before creating it; this one closed it.
            2
        );
        let pulls = sent(&stub, "POST", "/repos/acme/workspace/pulls");
        assert_eq!(pulls.len(), 2);
        let order: Vec<_> = stub
            .requests()
            .into_iter()
            .map(|r| (r.method, r.path_and_query))
            .collect();
        let opened = order
            .iter()
            .rposition(|(m, p)| m == "POST" && p == "/repos/acme/workspace/pulls");
        let closed = order
            .iter()
            .position(|(m, p)| m == "PATCH" && p == "/repos/acme/workspace/pulls/7");
        assert!(
            opened < closed,
            "the old PR closes only after the new one opened"
        );
        assert!(pulls[1].contains("bump obra/superpowers to cccccccccccc"));
        assert_eq!(
            board.for_row(&row(s).await),
            Some(BumpState::Open {
                number: 8,
                url: "https://github.com/acme/workspace/pull/8".into()
            })
        );
    }
);

store_matrix!(an_entry_without_a_ref_is_left_alone, |store: Arc<
    dyn Store,
>| async move {
    let s = store.as_ref();
    workspace(s, &file(false)).await;
    let stub = GithubStub::start().await;
    let board = BumpBoard::default();
    poll(s, &stub, true, &board).await;
    assert!(stub.requests().is_empty());
    assert_eq!(label(&row(s).await, &board), None);
});

store_matrix!(
    without_a_write_credential_the_owner_is_warned,
    |store: Arc<dyn Store>| async move {
        let s = store.as_ref();
        let text = file(true);
        workspace(s, &text).await;
        let stub = GithubStub::start().await;
        github(&stub, B, &text);
        let board = BumpBoard::default();
        poll(s, &stub, false, &board).await;
        assert!(stub.requests().iter().all(|r| r.method == "GET"));
        assert_eq!(
            label(&row(s).await, &board).as_deref(),
            Some("follows main, ref main is ahead; Axle can't open a PR in acme/workspace")
        );
    }
);

store_matrix!(a_ref_at_the_served_commit_opens_nothing, |store: Arc<
    dyn Store,
>| async move {
    let s = store.as_ref();
    let text = file(true);
    workspace(s, &text).await;
    let stub = GithubStub::start().await;
    github(&stub, A, &text);
    let board = BumpBoard::default();
    poll(s, &stub, true, &board).await;
    assert!(stub.requests().iter().all(|r| r.method == "GET"));
    assert_eq!(
        label(&row(s).await, &board).as_deref(),
        Some("follows main")
    );
});

store_matrix!(
    a_pr_the_owner_closed_at_a_head_is_not_reopened,
    |store: Arc<dyn Store>| async move {
        let s = store.as_ref();
        let text = file(true);
        workspace(s, &text).await;
        let stub = GithubStub::start().await;
        github(&stub, B, &text);
        let mut declined = pr(7, &B[..12]);
        declined["merged_at"] = serde_json::Value::Null;
        stub.get(&at("closed", B), vec![StubResponse::ok(json!([declined]))]);
        let board = BumpBoard::default();
        poll(s, &stub, true, &board).await;
        assert!(stub.requests().iter().all(|r| r.method == "GET"));
        assert_eq!(
            label(&row(s).await, &board).as_deref(),
            Some("follows main")
        );
    }
);

store_matrix!(
    two_files_following_one_source_get_separate_prs,
    |store: Arc<dyn Store>| async move {
        let s = store.as_ref();
        let text = file(true);
        workspace(s, &text).await;
        // The workspace repo is a project too, and its own file follows the same source.
        let project = s
            .upsert_project(
                "github.com/acme/workspace",
                "github.com/acme/workspace",
                now(),
            )
            .await
            .unwrap();
        let own = format!(
            "version = 1\n\n[[sources]]\nrepo = \"obra/superpowers\"\nrev = \"{A}\"\nref = \"main\"\n"
        );
        apply(
            s,
            now(),
            &FetchedFile {
                project: Some(project.id),
                commit: "p1",
                blob_sha: "p1",
                text: &own,
                trusted: false,
                fence: None,
            },
        )
        .await
        .unwrap();
        for c in s.open_pending_changes().await.unwrap() {
            decide(s, now(), c.id, true, "owner")
                .await
                .unwrap()
                .unwrap();
        }
        let stub = GithubStub::start().await;
        github(&stub, B, &text);
        let project_branch = format!(
            "{}{}",
            branch_prefix("obra/superpowers", ".axle/config.toml", "main"),
            &B[..12]
        );
        assert_ne!(project_branch, branch(B));
        stub.get(
            "/repos/acme/workspace",
            vec![StubResponse::ok(
                json!({ "id": 1, "full_name": WS, "default_branch": "main" }),
            )],
        );
        let content = base64::engine::general_purpose::STANDARD.encode(&own);
        stub.get(
            "/repos/acme/workspace/contents/.axle/config.toml?ref=main",
            vec![StubResponse::ok(json!({
                "type": "file", "encoding": "base64", "sha": "blob2",
                "size": own.len(), "content": content
            }))],
        );
        stub.on(
            "PUT",
            "/repos/acme/workspace/contents/.axle/config.toml",
            vec![StubResponse::ok(json!({}))],
        );
        for b in [branch(B), project_branch.clone()] {
            for state in ["open", "closed"] {
                stub.get(
                    &format!("/repos/acme/workspace/pulls?state={state}&head=acme:{b}"),
                    vec![StubResponse::ok(json!([]))],
                );
            }
        }
        stub.on(
            "POST",
            "/repos/acme/workspace/pulls",
            vec![
                StubResponse::json(
                    201,
                    json!({ "number": 7, "html_url": "https://github.com/acme/workspace/pull/7" }),
                ),
                StubResponse::json(
                    201,
                    json!({ "number": 8, "html_url": "https://github.com/acme/workspace/pull/8" }),
                ),
            ],
        );
        let board = BumpBoard::default();
        poll(s, &stub, true, &board).await;
        let refs = sent(&stub, "POST", "/repos/acme/workspace/git/refs");
        assert_eq!(refs.len(), 2);
        assert!(refs.iter().any(|r| r.contains(&branch(B))));
        assert!(refs.iter().any(|r| r.contains(&project_branch)));
        assert_eq!(sent(&stub, "POST", "/repos/acme/workspace/pulls").len(), 2);
        assert!(stub.requests().iter().all(|r| r.method != "PATCH"));
        let live = s.live_config_snapshots().await.unwrap();
        let mine = file_entries(&live, Some(&project)).remove(0);
        assert!(matches!(board.for_row(&mine), Some(BumpState::Open { .. })));
        assert!(matches!(
            board.for_row(&row(s).await),
            Some(BumpState::Open { .. })
        ));
    }
);

store_matrix!(
    an_entry_whose_ref_changed_in_the_file_waits,
    |store: Arc<dyn Store>| async move {
        let s = store.as_ref();
        workspace(s, &file(true)).await;
        let stub = GithubStub::start().await;
        // The branch's file follows `dev` now; that change waits for approval.
        github(
            &stub,
            B,
            &file(true).replace("ref = \"main\"", "ref = \"dev\""),
        );
        let board = BumpBoard::default();
        poll(s, &stub, true, &board).await;
        assert!(stub.requests().iter().all(|r| r.method == "GET"));
        assert_eq!(
            label(&row(s).await, &board).as_deref(),
            Some("follows main")
        );
    }
);

store_matrix!(
    a_stale_pr_is_closed_when_the_current_one_exists,
    |store: Arc<dyn Store>| async move {
        let s = store.as_ref();
        let text = file(true);
        workspace(s, &text).await;
        let stub = GithubStub::start().await;
        github(&stub, B, &text);
        // An earlier close of the PR at C... failed: it is still open beside the current one.
        stub.get(
            &at("open", B),
            vec![StubResponse::ok(json!([pr(7, &B[..12])]))],
        );
        stub.get(
            PULLS,
            vec![StubResponse::ok(json!([pr(7, &B[..12]), pr(5, &C[..12])]))],
        );
        stub.on(
            "PATCH",
            "/repos/acme/workspace/pulls/5",
            vec![StubResponse::ok(json!({}))],
        );
        let board = BumpBoard::default();
        poll(s, &stub, true, &board).await;
        assert_eq!(
            sent(&stub, "PATCH", "/repos/acme/workspace/pulls/5").len(),
            1
        );
        assert!(sent(&stub, "PATCH", "/repos/acme/workspace/pulls/7").is_empty());
        assert!(sent(&stub, "POST", "/repos/acme/workspace/pulls").is_empty());
        assert_eq!(
            label(&row(s).await, &board).as_deref(),
            Some("follows main, update PR #7 open")
        );
    }
);

store_matrix!(
    a_replica_that_does_not_poll_reads_the_open_pr_by_its_branch,
    |store: Arc<dyn Store>| async move {
        let s = store.as_ref();
        workspace(s, &file(true)).await;
        let stub = GithubStub::start().await;
        // Another file's bump PR, one against another base and a lookalike branch are not
        // this entry's.
        let mut other_file = pr(5, &C[..12]);
        other_file["head"]["ref"] = json!(format!(
            "{}{}",
            branch_prefix("obra/superpowers", ".axle/config.toml", "main"),
            &C[..12]
        ));
        let mut other_base = pr(6, &C[..12]);
        other_base["base"]["ref"] = json!("dev");
        let lookalike = pr(4, "bbbbbbbbbbbbx");
        stub.get(
            PULLS,
            vec![StubResponse::ok(json!([
                other_file,
                other_base,
                lookalike,
                pr(7, &B[..12])
            ]))],
        );
        let board = BumpBoard::default();
        look(s, &stub, &board).await;
        assert_eq!(
            label(&row(s).await, &board).as_deref(),
            Some("follows main, update PR #7 open")
        );
        // Kept for a few minutes: the next page reads nothing.
        let reads = stub.requests().len();
        look(s, &stub, &board).await;
        assert_eq!(stub.requests().len(), reads);
    }
);

store_matrix!(
    no_open_pr_is_cached_and_the_leader_never_looks_up,
    |store: Arc<dyn Store>| async move {
        let s = store.as_ref();
        let text = file(true);
        workspace(s, &text).await;
        let stub = GithubStub::start().await;
        stub.get(PULLS, vec![StubResponse::ok(json!([]))]);
        let board = BumpBoard::default();
        look(s, &stub, &board).await;
        assert_eq!(sent(&stub, "GET", PULLS).len(), 1);
        assert_eq!(
            label(&row(s).await, &board).as_deref(),
            Some("follows main")
        );
        look(s, &stub, &board).await;
        assert_eq!(sent(&stub, "GET", PULLS).len(), 1);

        // A replica that polled shows its poll and reads nothing more.
        github(&stub, A, &text);
        let polled = BumpBoard::default();
        poll(s, &stub, true, &polled).await;
        let reads = stub.requests().len();
        look(s, &stub, &polled).await;
        assert_eq!(stub.requests().len(), reads);
    }
);

store_matrix!(
    a_failed_read_shows_no_pr,
    |store: Arc<dyn Store>| async move {
        let s = store.as_ref();
        workspace(s, &file(true)).await;
        let stub = GithubStub::start().await;
        stub.get(PULLS, vec![StubResponse::status(500)]);
        let board = BumpBoard::default();
        look(s, &stub, &board).await;
        assert_eq!(
            label(&row(s).await, &board).as_deref(),
            Some("follows main")
        );
    }
);

store_matrix!(a_bump_pr_past_the_first_page_is_found, |store: Arc<
    dyn Store,
>| async move {
    let s = store.as_ref();
    workspace(s, &file(true)).await;
    let stub = GithubStub::start().await;
    // 100 newer PRs from other branches fill the first page.
    let others: Vec<_> = (1000..1100)
        .map(|n| {
            let mut p = pr(n, &C[..12]);
            p["head"]["ref"] = json!(format!("feature-{n}"));
            p
        })
        .collect();
    let next = format!("{PULLS}&page=2");
    stub.get(
        PULLS,
        vec![StubResponse::ok(json!(others)).header(
            "link",
            &format!(
                "<{}{next}>; rel=\"next\", <{}{next}>; rel=\"last\"",
                stub.url, stub.url
            ),
        )],
    );
    stub.get(&next, vec![StubResponse::ok(json!([pr(7, &B[..12])]))]);
    let board = BumpBoard::default();
    look(s, &stub, &board).await;
    assert_eq!(sent(&stub, "GET", &next).len(), 1);
    assert_eq!(
        label(&row(s).await, &board).as_deref(),
        Some("follows main, update PR #7 open")
    );
});
