//! Source polls: review cards, automatic updates for trusted owners, and moved repositories,
//! against a stubbed GitHub, with identical results in both stores.
use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::delivery::engine::github::transport::Transport;
use axle::delivery::github::credentials::{
    CredentialError, GithubCredentials, Resolved, SecretToken, TokenPurpose,
};
use axle::delivery::links::RepoRef;
use axle::service::sources::updates::{KIND, PollOutcome, decide, poll_source};
use axle::store::{AgentSource, AgentSourceWrite, SourceMove, SourcePollWrite, Store};
use common::github_stub::{GithubStub, StubResponse};
use serde_json::json;
use time::macros::datetime;

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const C: &str = "cccccccccccccccccccccccccccccccccccccccc";
const SKILL: &str = "skills/a/SKILL.md";

/// Anonymous reads only.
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
    datetime!(2026-12-24 12:00 UTC)
}

fn transport(stub: &GithubStub) -> Transport {
    Transport::new(
        stub.url.clone(),
        Arc::new(NoCredentials),
        Arc::new(TestClock::new(now())),
        4,
        Some(60),
    )
}

/// `repo` at `commit` holds one file, `path`, with `body` (its blob SHA is `blob`).
fn commit_files(stub: &GithubStub, repo: &str, commit: &str, files: &[(&str, &str, &str)]) {
    let tree: Vec<_> = files
        .iter()
        .map(|(path, blob, body)| json!({"path": path, "type": "blob", "sha": blob, "size": body.len()}))
        .collect();
    stub.get(
        &format!("/repos/{repo}/git/trees/{commit}?recursive=1"),
        vec![StubResponse::ok(json!({"truncated": false, "tree": tree}))],
    );
    for (path, blob, body) in files {
        let content = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, body);
        stub.get(
            &format!("/repos/{repo}/contents/{path}?ref={commit}"),
            vec![StubResponse::ok(json!({
                "sha": blob, "encoding": "base64", "content": content, "size": body.len()
            }))],
        );
    }
}

/// `main` names `commit`, a descendant of the subscribed commit `A`.
fn head(stub: &GithubStub, repo: &str, commit: &str) {
    stub.get(
        &format!("/repos/{repo}/commits?per_page=1&sha=main"),
        vec![StubResponse::ok(json!([{ "sha": commit }]))],
    );
    stub.get(
        &format!("/repos/{repo}/compare/{A}...{commit}?per_page=1"),
        vec![StubResponse::ok(json!({ "status": "ahead" }))],
    );
}

fn skill(body: &str) -> String {
    format!("---\nname: a\ndescription: A\n---\n{body}\n")
}

async fn subscribe(store: &dyn Store, repo: &str, policy: &str) -> AgentSource {
    store
        .put_source(&AgentSourceWrite {
            id: uuid::Uuid::now_v7(),
            repo: repo.into(),
            path: String::new(),
            reference: "main".into(),
            revision: A.into(),
            policy: policy.into(),
            mode: "serve".into(),
            applies_to: json!("all"),
            audience: json!([]),
            live_commit: None,
            seen_commit: Some(A.into()),
            origin: None,
            now: now(),
        })
        .await
        .unwrap()
}

async fn source(store: &dyn Store, repo: &str) -> AgentSource {
    store
        .list_sources()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.repo == repo)
        .unwrap()
}

store_matrix!(
    review_opens_one_card_per_source_and_approval_pins,
    |store: Arc<dyn Store>| async move {
        let stub = GithubStub::start().await;
        let t = transport(&stub);
        let repo = "acme/skills";
        let (old, new, newer) = (skill("old"), skill("new"), skill("newer"));
        commit_files(&stub, repo, A, &[(SKILL, "1", &old)]);
        commit_files(&stub, repo, B, &[(SKILL, "2", &new)]);
        commit_files(&stub, repo, C, &[(SKILL, "3", &newer)]);
        let s = subscribe(&*store, repo, "review").await;

        head(&stub, repo, A);
        assert_eq!(
            poll_source(&*store, &t, &s, &[], now()).await.unwrap(),
            PollOutcome::Unchanged
        );

        head(&stub, repo, B);
        assert_eq!(
            poll_source(&*store, &t, &s, &[], now()).await.unwrap(),
            PollOutcome::Review
        );
        let s = source(&*store, repo).await;
        assert_eq!(
            (s.revision.as_str(), s.seen_commit.as_deref()),
            (A, Some(B))
        );
        let open = store.open_pending_changes().await.unwrap();
        assert_eq!(open.len(), 1);
        let card = open[0].to_value.clone().unwrap();
        assert_eq!(
            (card["kind"].as_str(), card["to"].as_str()),
            (Some("update"), Some(B))
        );
        let diff = card["files"][0]["diff"].as_str().unwrap();
        assert!(diff.contains("-old") && diff.contains("+new"), "{diff}");
        assert_eq!(
            poll_source(&*store, &t, &s, &[], now()).await.unwrap(),
            PollOutcome::Unchanged,
            "the seen commit is not carded twice"
        );

        // A newer commit replaces the open card; the approved commit stays.
        head(&stub, repo, C);
        assert_eq!(
            poll_source(&*store, &t, &s, &[], now()).await.unwrap(),
            PollOutcome::Review
        );
        let open = store.open_pending_changes().await.unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].to_value.as_ref().unwrap()["to"], C);
        assert_eq!(source(&*store, repo).await.revision, A);
        assert!(
            decide(&*store, open[0].id, true, "owner", now())
                .await
                .unwrap()
        );
        assert_eq!(source(&*store, repo).await.revision, C);
        assert!(store.open_pending_changes().await.unwrap().is_empty());
    }
);

store_matrix!(auto_applies_for_trusted_owners_and_reverts, |store: Arc<
    dyn Store,
>| async move {
    let stub = GithubStub::start().await;
    let t = transport(&stub);
    let (old, new) = (skill("old"), skill("new"));
    for repo in ["acme/skills", "other/skills"] {
        commit_files(&stub, repo, A, &[(SKILL, "1", &old)]);
        commit_files(&stub, repo, B, &[(SKILL, "2", &new)]);
        head(&stub, repo, B);
    }
    let trusted = ["ACME".to_string()];

    let s = subscribe(&*store, "acme/skills", "auto").await;
    assert_eq!(
        poll_source(&*store, &t, &s, &trusted, now()).await.unwrap(),
        PollOutcome::AutoApplied
    );
    assert_eq!(source(&*store, "acme/skills").await.revision, B);
    let card = store.open_pending_changes().await.unwrap().remove(0);
    assert_eq!(card.to_value.as_ref().unwrap()["kind"], "auto");
    assert!(
        decide(&*store, card.id, false, "owner", now())
            .await
            .unwrap()
    );
    let reverted = source(&*store, "acme/skills").await;
    assert_eq!(
        (reverted.revision.as_str(), reverted.seen_commit.as_deref()),
        (A, Some(B))
    );
    assert_eq!(
        poll_source(&*store, &t, &reverted, &trusted, now())
            .await
            .unwrap(),
        PollOutcome::Unchanged,
        "a reverted commit is not applied again"
    );

    // Untrusted: the same update falls back to review.
    let s = subscribe(&*store, "other/skills", "auto").await;
    assert_eq!(
        poll_source(&*store, &t, &s, &trusted, now()).await.unwrap(),
        PollOutcome::Review
    );
    assert_eq!(source(&*store, "other/skills").await.revision, A);
    let card = store.open_pending_changes().await.unwrap().remove(0);
    assert_eq!(
        card.to_value.as_ref().unwrap()["reasons"],
        json!(["the owner is not trusted"])
    );
});

/// An `auto` source subscribed at `A`, whose `main` moved to `B` with `files`; `acme` is a
/// trusted owner.
async fn moved_auto(store: &dyn Store, repo: &str, files: &[(&str, &str, &str)]) -> GithubStub {
    use axle::settings::SettingScope;
    let stub = GithubStub::start().await;
    commit_files(&stub, repo, A, &[(SKILL, "1", &skill("old"))]);
    commit_files(&stub, repo, B, files);
    head(&stub, repo, B);
    for commit in [A, B] {
        stub.get(
            &format!("/repos/{repo}/commits?per_page=1&sha={commit}"),
            vec![StubResponse::ok(json!([{ "sha": commit }]))],
        );
    }
    store
        .put_setting(
            SettingScope::User,
            "sources.trusted_owners",
            Some(&json!(["acme"])),
            "human",
            now(),
        )
        .await
        .unwrap();
    subscribe(store, repo, "auto").await;
    stub
}

/// `axl sources refresh` of `moved_auto`. Returns the refresh's `update` and the stored source.
async fn refresh_auto(
    store: &dyn Store,
    repo: &str,
    files: &[(&str, &str, &str)],
) -> (&'static str, AgentSource) {
    let stub = moved_auto(store, repo, files).await;
    let t = transport(&stub);
    let (saved, checked) = axle::service::sources::refresh(store, &t, repo, now())
        .await
        .unwrap();
    assert_eq!(
        saved.revision, checked.commit,
        "read at the commit it serves"
    );
    let update = checked.update.unwrap();
    // A second refresh changes nothing: the poll saw this head.
    let (_, again) = axle::service::sources::refresh(store, &t, repo, now())
        .await
        .unwrap();
    let expected_again = if update == "applied" {
        "at_head"
    } else {
        update
    };
    assert_eq!(again.update, Some(expected_again));
    (update, source(store, repo).await)
}

fn open_card(cards: Vec<axle::store::PendingChange>, repo: &str) -> serde_json::Value {
    let mine: Vec<_> = cards
        .into_iter()
        .filter(|c| c.kind == KIND && c.subject == repo)
        .collect();
    assert_eq!(mine.len(), 1, "one card");
    mine[0].to_value.clone().unwrap()
}

store_matrix!(
    refresh_of_an_untrusted_auto_source_opens_a_card,
    |store: Arc<dyn Store>| async move {
        let repo = "other/skills";
        let (update, s) = refresh_auto(&*store, repo, &[(SKILL, "2", &skill("new"))]).await;
        assert_eq!(update, "review");
        assert_eq!(
            (s.revision.as_str(), s.seen_commit.as_deref()),
            (A, Some(B))
        );
        let card = open_card(store.open_pending_changes().await.unwrap(), repo);
        assert_eq!(card["kind"], "update");
        assert_eq!(card["reasons"], json!(["the owner is not trusted"]));
    }
);

store_matrix!(
    refresh_of_a_trusted_markdown_update_applies_with_a_revert_card,
    |store: Arc<dyn Store>| async move {
        let repo = "acme/skills";
        let (update, s) = refresh_auto(&*store, repo, &[(SKILL, "2", &skill("new"))]).await;
        assert_eq!(update, "applied");
        assert_eq!(s.revision, B);
        let card = open_card(store.open_pending_changes().await.unwrap(), repo);
        assert_eq!(card["kind"], "auto");
        // Reverted, a refresh does not apply it again.
        let id = store.open_pending_changes().await.unwrap()[0].id;
        assert!(decide(&*store, id, false, "owner", now()).await.unwrap());
        let stub = GithubStub::start().await;
        let t = transport(&stub);
        head(&stub, repo, B);
        commit_files(&stub, repo, A, &[(SKILL, "1", &skill("old"))]);
        stub.get(
            &format!("/repos/{repo}/commits?per_page=1&sha={A}"),
            vec![StubResponse::ok(json!([{ "sha": A }]))],
        );
        let (_, checked) = axle::service::sources::refresh(&*store, &t, repo, now())
            .await
            .unwrap();
        assert_eq!(
            checked.update,
            Some("decided"),
            "behind, by the owner's choice"
        );
        assert_eq!(source(&*store, repo).await.revision, A);
    }
);

store_matrix!(
    refresh_of_a_trusted_non_markdown_update_opens_a_card,
    |store: Arc<dyn Store>| async move {
        let repo = "acme/tools";
        let files = [
            (SKILL, "1", skill("old")),
            ("scripts/run.sh", "4", "echo hi\n".to_string()),
        ];
        let files: Vec<_> = files.iter().map(|(p, b, t)| (*p, *b, t.as_str())).collect();
        let (update, s) = refresh_auto(&*store, repo, &files).await;
        assert_eq!(update, "review");
        assert_eq!(s.revision, A);
        let card = open_card(store.open_pending_changes().await.unwrap(), repo);
        assert_eq!(
            card["reasons"],
            json!(["the update touches a script or another non-markdown file"])
        );
    }
);

store_matrix!(
    a_rewritten_history_is_never_applied_automatically,
    |store: Arc<dyn Store>| async move {
        let stub = GithubStub::start().await;
        let t = transport(&stub);
        let trusted = ["acme".to_string()];
        // Force-pushed: the new head diverged from the served commit.
        let pushed = "acme/pushed";
        commit_files(&stub, pushed, A, &[(SKILL, "1", &skill("old"))]);
        commit_files(&stub, pushed, B, &[(SKILL, "2", &skill("new"))]);
        head(&stub, pushed, B);
        stub.get(
            &format!("/repos/{pushed}/compare/{A}...{B}?per_page=1"),
            vec![StubResponse::ok(json!({ "status": "diverged" }))],
        );
        // Deleted and re-created: GitHub knows neither the served commit nor its tree.
        let recreated = "acme/recreated";
        commit_files(&stub, recreated, B, &[(SKILL, "2", &skill("new"))]);
        stub.get(
            &format!("/repos/{recreated}/commits?per_page=1&sha=main"),
            vec![StubResponse::ok(json!([{ "sha": B }]))],
        );

        for repo in [pushed, recreated] {
            let s = subscribe(&*store, repo, "auto").await;
            assert_eq!(
                poll_source(&*store, &t, &s, &trusted, now()).await.unwrap(),
                PollOutcome::Review,
                "{repo}"
            );
            assert_eq!(source(&*store, repo).await.revision, A, "{repo}");
            let card = store
                .open_pending_changes()
                .await
                .unwrap()
                .into_iter()
                .find(|c| c.subject == repo)
                .unwrap()
                .to_value
                .unwrap();
            assert_eq!(
                (card["kind"].as_str(), card["rewritten"].as_bool()),
                (Some("update"), Some(true)),
                "{repo}"
            );
            assert!(
                card["reasons"].as_array().unwrap().contains(&json!(
                    "the history was rewritten or the repository re-created"
                )),
                "{repo}: {}",
                card["reasons"]
            );
        }
        let card = store
            .open_pending_changes()
            .await
            .unwrap()
            .into_iter()
            .find(|c| c.subject == recreated)
            .unwrap()
            .to_value
            .unwrap();
        assert_eq!(card["files"][0]["status"], "added");
    }
);

store_matrix!(a_gone_repository_is_pinned_until_approved, |store: Arc<
    dyn Store,
>| async move {
    let stub = GithubStub::start().await; // Nothing scripted: every read is a 404.
    let t = transport(&stub);
    let s = subscribe(&*store, "acme/gone", "review").await;
    assert_eq!(
        poll_source(&*store, &t, &s, &[], now()).await.unwrap(),
        PollOutcome::Gone
    );
    let pinned = source(&*store, "acme/gone").await;
    assert_eq!(
        (pinned.policy.as_str(), pinned.revision.as_str()),
        ("pin", A)
    );
    assert_eq!(
        poll_source(&*store, &t, &pinned, &[], now()).await.unwrap(),
        PollOutcome::Pinned
    );
    let card = store.open_pending_changes().await.unwrap().remove(0);
    assert_eq!(
        (
            card.kind.as_str(),
            card.to_value.as_ref().unwrap()["kind"].as_str()
        ),
        (KIND, Some("gone"))
    );
    assert!(
        decide(&*store, card.id, true, "owner", now())
            .await
            .unwrap()
    );
    assert_eq!(source(&*store, "acme/gone").await.policy, "review");
});

store_matrix!(
    a_stale_move_writes_nothing,
    |store: Arc<dyn Store>| async move {
        let s = subscribe(&*store, "acme/stale", "review").await;
        let stale = SourceMove {
            source_id: s.id,
            expect: B.into(),
            revision: C.into(),
            policy: None,
            follows: None,
        };
        let change = axle::store::PendingChangeWrite {
            id: uuid::Uuid::now_v7(),
            kind: KIND.into(),
            subject: s.repo.clone(),
            from_value: None,
            to_value: Some(json!({"kind": "update", "source_id": s.id, "from": B, "to": C})),
            snapshot_id: None,
            created_at: now(),
        };
        let poll = SourcePollWrite {
            source_id: s.id,
            expect_rev: A.into(),
            expect_policy: "review".into(),
            seen_commit: Some(C.into()),
            apply: Some(stale.clone()),
            change: Some(change.clone()),
            now: now(),
        };
        assert!(!store.record_source_poll(&poll).await.unwrap());
        assert!(store.open_pending_changes().await.unwrap().is_empty());
        assert_eq!(
            source(&*store, "acme/stale").await.seen_commit.as_deref(),
            Some(A)
        );

        // Approving a card written for another served commit is refused and stays open.
        let poll = SourcePollWrite {
            apply: None,
            ..poll
        };
        assert!(store.record_source_poll(&poll).await.unwrap());
        assert!(
            !store
                .decide_source_change(change.id, "approved", "owner", now(), Some(&stale))
                .await
                .unwrap()
        );
        assert_eq!(store.open_pending_changes().await.unwrap().len(), 1);
        assert_eq!(source(&*store, "acme/stale").await.revision, A);
        assert!(matches!(
            store
                .decide_source_change(uuid::Uuid::now_v7(), "approved", "owner", now(), None)
                .await,
            Err(axle::store::StoreError::NotFound(_))
        ));
    }
);

store_matrix!(
    a_poll_of_a_source_that_moved_writes_nothing,
    |store: Arc<dyn Store>| async move {
        // The poll read the source at B, but it serves A now (a decision won meanwhile).
        let s = subscribe(&*store, "acme/moved", "review").await;
        let poll = SourcePollWrite {
            source_id: s.id,
            expect_rev: B.into(),
            expect_policy: "review".into(),
            seen_commit: Some(C.into()),
            apply: None,
            change: Some(axle::store::PendingChangeWrite {
                id: uuid::Uuid::now_v7(),
                kind: KIND.into(),
                subject: s.repo.clone(),
                from_value: None,
                to_value: Some(json!({"kind": "update", "source_id": s.id, "from": B, "to": C})),
                snapshot_id: None,
                created_at: now(),
            }),
            now: now(),
        };
        assert!(!store.record_source_poll(&poll).await.unwrap());
        assert!(store.open_pending_changes().await.unwrap().is_empty());
        assert_eq!(
            source(&*store, "acme/moved").await.seen_commit.as_deref(),
            Some(A)
        );
    }
);

store_matrix!(a_poll_read_before_a_pin_writes_nothing, |store: Arc<
    dyn Store,
>| async move {
    // An automatic poll read the source at A under `auto`; the owner pins it before the
    // poll writes its move to B.
    let read = subscribe(&*store, "acme/pinned", "auto").await;
    let pinned = axle::service::sources::set_policy(
        &*store,
        "acme/pinned",
        axle::service::sources::Policy::Pin,
        now(),
    )
    .await
    .unwrap();
    assert_eq!(
        (pinned.policy.as_str(), pinned.revision.as_str()),
        ("pin", A)
    );
    let poll = SourcePollWrite {
        source_id: read.id,
        expect_rev: read.revision.clone(),
        expect_policy: read.policy.clone(),
        seen_commit: Some(B.into()),
        apply: Some(SourceMove {
            source_id: read.id,
            expect: read.revision.clone(),
            revision: B.into(),
            policy: None,
            follows: None,
        }),
        change: None,
        now: now(),
    };
    assert!(!store.record_source_poll(&poll).await.unwrap());
    let after = source(&*store, "acme/pinned").await;
    assert_eq!(
        (
            after.policy.as_str(),
            after.revision.as_str(),
            after.seen_commit.as_deref()
        ),
        ("pin", A, Some(A))
    );
});

const OFFICIAL: &str = "ReyemTech/axle-plugins";

store_matrix!(
    the_official_marketplace_is_subscribed_and_served_after_one_click,
    |store: Arc<dyn Store>| async move {
        use axle::service::sources::{bootstrap_builtin_sources, decide_install};
        let stub = GithubStub::start().await;
        let t = transport(&stub);
        stub.skills_repo("reyemtech/axle-plugins", A); // The forge path is lower case.
        bootstrap_builtin_sources(&*store, &t, now()).await.unwrap();
        let sources = store.list_sources().await.unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].repo, OFFICIAL);
        assert_eq!(sources[0].policy, "review");
        assert_eq!(
            sources[0].live_commit, None,
            "nothing is enabled by default"
        );
        let cards: Vec<_> = store
            .open_pending_changes()
            .await
            .unwrap()
            .into_iter()
            .filter(|c| c.kind == "source_install")
            .collect();
        assert_eq!(cards.len(), 1, "the contents card shows");
        let v = cards[0].to_value.clone().unwrap();
        assert_eq!(v["trust"], "official");
        assert!(
            v["warning"]
                .as_str()
                .unwrap()
                .starts_with(&format!("Official marketplace {OFFICIAL}"))
        );
        assert!(v["warning"].as_str().unwrap().contains(A));
        // A second reconcile asks nothing new and reads no tree.
        let trees = || {
            stub.paths()
                .iter()
                .filter(|p| p.contains("/git/trees/"))
                .count()
        };
        let before = trees();
        bootstrap_builtin_sources(&*store, &t, now()).await.unwrap();
        assert_eq!(trees(), before);
        // One click: the card is approved and the commit goes live.
        assert!(
            decide_install(&*store, cards[0].id, true, "owner", now())
                .await
                .unwrap()
        );
        let source = store.list_sources().await.unwrap().remove(0);
        assert_eq!(source.live_commit.as_deref(), Some(A));
        assert_eq!(source.origin.as_deref(), Some("official"));
        assert!(!axle::service::skills::official_pending(&source));
    }
);

store_matrix!(
    turning_the_official_marketplace_off_drops_it_until_approved,
    |store: Arc<dyn Store>| async move {
        use axle::service::sources::bootstrap_builtin_sources;
        use axle::settings::SettingScope;
        let stub = GithubStub::start().await;
        let t = transport(&stub);
        stub.skills_repo("reyemtech/axle-plugins", A); // The forge path is lower case.
        stub.skills_repo("acme/market", B);
        bootstrap_builtin_sources(&*store, &t, now()).await.unwrap();
        assert_eq!(store.list_sources().await.unwrap().len(), 1);
        // Another official repository: the unapproved default one goes, the new one comes.
        store
            .put_setting(
                SettingScope::User,
                "registry.official_repo",
                Some(&json!("acme/market")),
                "human",
                now(),
            )
            .await
            .unwrap();
        bootstrap_builtin_sources(&*store, &t, now()).await.unwrap();
        let repos: Vec<_> = store
            .list_sources()
            .await
            .unwrap()
            .into_iter()
            .map(|s| s.repo)
            .collect();
        assert_eq!(repos, vec!["acme/market".to_string()]);
        // Off: nothing official is subscribed.
        store
            .put_setting(
                SettingScope::User,
                "registry.official",
                Some(&json!("off")),
                "human",
                now(),
            )
            .await
            .unwrap();
        bootstrap_builtin_sources(&*store, &t, now()).await.unwrap();
        assert!(store.list_sources().await.unwrap().is_empty());
    }
);

store_matrix!(
    an_unapproved_official_source_never_goes_live_automatically,
    |store: Arc<dyn Store>| async move {
        let stub = GithubStub::start().await;
        let t = transport(&stub);
        let repo = "reyemtech/axle-plugins"; // The forge path is lower case.
        let (old, new) = (skill("old"), skill("new"));
        commit_files(&stub, repo, A, &[(SKILL, "1", &old)]);
        commit_files(&stub, repo, B, &[(SKILL, "2", &new)]);
        head(&stub, repo, B);
        // Trusted and markdown-only: everything but the approval allows an automatic update.
        let s = store
            .put_source(&AgentSourceWrite {
                id: uuid::Uuid::now_v7(),
                repo: OFFICIAL.into(),
                path: String::new(),
                reference: "main".into(),
                revision: A.into(),
                policy: "auto".into(),
                mode: "serve".into(),
                applies_to: json!("all"),
                audience: json!([]),
                live_commit: None,
                seen_commit: Some(A.into()),
                origin: Some("official".into()),
                now: now(),
            })
            .await
            .unwrap();
        assert_eq!(
            poll_source(&*store, &t, &s, &[OFFICIAL.to_string()], now())
                .await
                .unwrap(),
            PollOutcome::Review
        );
        let after = source(&*store, OFFICIAL).await;
        assert_eq!(after.revision, A);
        assert_eq!(after.live_commit, None, "still not live");
        let card = store.open_pending_changes().await.unwrap().remove(0);
        assert_eq!(card.to_value.as_ref().unwrap()["kind"], "update");
        assert_eq!(
            card.to_value.as_ref().unwrap()["reasons"],
            json!(["the install decision for the served commit is not approved"])
        );
    }
);

store_matrix!(
    a_custom_official_repo_named_away_before_approval_is_removed,
    |store: Arc<dyn Store>| async move {
        use axle::service::sources::bootstrap_builtin_sources;
        use axle::settings::SettingScope;
        let stub = GithubStub::start().await;
        let t = transport(&stub);
        stub.skills_repo("acme/market", A);
        stub.skills_repo("acme/other", B);
        let set = |repo: &'static str| {
            let store = store.clone();
            async move {
                store
                    .put_setting(
                        SettingScope::User,
                        "registry.official_repo",
                        Some(&json!(repo)),
                        "human",
                        now(),
                    )
                    .await
                    .unwrap();
            }
        };
        set("acme/market").await;
        bootstrap_builtin_sources(&*store, &t, now()).await.unwrap();
        // Neither the default nor the configured repo any more: the marker still finds it.
        set("acme/other").await;
        bootstrap_builtin_sources(&*store, &t, now()).await.unwrap();
        let sources = store.list_sources().await.unwrap();
        let repos: Vec<_> = sources.iter().map(|s| s.repo.as_str()).collect();
        assert_eq!(repos, vec!["acme/other"]);
        assert!(axle::service::skills::official_pending(&sources[0]));
    }
);

store_matrix!(a_new_commit_reads_only_its_changed_files, |store: Arc<
    dyn Store,
>| async move {
    let stub = GithubStub::start().await;
    let t = transport(&stub);
    // The blob cache lives for the process: a unique repo keeps `cargo test` runs apart.
    let repo = &format!("acme/blobs-{}", uuid::Uuid::now_v7().simple());
    let same = skill("same");
    commit_files(
        &stub,
        repo,
        A,
        &[(SKILL, "s1", &same), ("README.md", "r1", "one")],
    );
    commit_files(
        &stub,
        repo,
        B,
        &[(SKILL, "s1", &same), ("README.md", "r2", "two")],
    );
    let mut s = subscribe(&*store, repo, "review").await;
    let first = axle::service::sources::fetch_source_layout(&t, &s)
        .await
        .unwrap();
    s.revision = B.into();
    let second = axle::service::sources::fetch_source_layout(&t, &s)
        .await
        .unwrap();
    assert_eq!(first.contents.skills.len(), 1);
    assert_eq!(first.contents.skills, second.contents.skills);
    let reads = |path: &str| stub.paths().iter().filter(|p| p.contains(path)).count();
    assert_eq!(
        reads(&format!("/contents/{SKILL}?")),
        1,
        "{:?}",
        stub.paths()
    );
    assert_eq!(reads("/contents/README.md?"), 2, "{:?}", stub.paths());
});

store_matrix!(
    refresh_of_a_head_that_changes_nothing_under_the_path_says_so,
    |store: Arc<dyn Store>| async move {
        let repo = "acme/same";
        let (update, s) = refresh_auto(&*store, repo, &[(SKILL, "1", &skill("old"))]).await;
        assert_eq!(update, "unchanged_path");
        assert_eq!(
            (s.revision.as_str(), s.seen_commit.as_deref()),
            (A, Some(B))
        );
        assert!(store.open_pending_changes().await.unwrap().is_empty());
    }
);

store_matrix!(re_adding_an_untrusted_source_opens_a_card, |store: Arc<
    dyn Store,
>| async move {
    let repo = "other/skills";
    let stub = moved_auto(&*store, repo, &[(SKILL, "2", &skill("new"))]).await;
    let (saved, checked) = axle::service::sources::add(
        &*store,
        &transport(&stub),
        &format!("{repo}@main"),
        axle::service::sources::Mode::Serve,
        json!("all"),
        false,
        now(),
    )
    .await
    .unwrap();
    // Not moved to the head: the poll's rules decide, and an untrusted owner gets a card.
    assert_eq!((saved.revision.as_str(), checked.commit.as_str()), (A, A));
    assert_eq!(checked.update, Some("review"));
    assert_eq!(checked.newer_commit.as_deref(), Some(B));
    assert_eq!(source(&*store, repo).await.revision, A);
    let card = open_card(store.open_pending_changes().await.unwrap(), repo);
    assert_eq!(card["kind"], "update");
    assert_eq!(card["reasons"], json!(["the owner is not trusted"]));
});

store_matrix!(
    a_refresh_of_a_gone_repository_pins_it_with_a_card,
    |store: Arc<dyn Store>| async move {
        let stub = GithubStub::start().await; // Nothing scripted: every read is a 404.
        subscribe(&*store, "acme/gone", "auto").await;
        let (saved, checked) =
            axle::service::sources::refresh(&*store, &transport(&stub), "acme/gone", now())
                .await
                .unwrap();
        assert_eq!(checked.update, Some("gone"));
        assert_eq!((saved.policy.as_str(), saved.revision.as_str()), ("pin", A));
        let card = open_card(store.open_pending_changes().await.unwrap(), "acme/gone");
        assert_eq!(card["kind"], "gone");
    }
);

store_matrix!(a_guarded_put_loses_to_a_concurrent_pin, |store: Arc<
    dyn Store,
>| async move {
    let repo = "acme/guarded";
    // A refresh read the source under `review` at A; the owner pins it before the save.
    let read = subscribe(&*store, repo, "review").await;
    axle::service::sources::set_policy(&*store, repo, axle::service::sources::Policy::Pin, now())
        .await
        .unwrap();
    let write = AgentSourceWrite {
        id: read.id,
        repo: read.repo.clone(),
        path: read.path.clone(),
        reference: read.reference.clone(),
        revision: A.into(),
        policy: "review".into(),
        mode: "install".into(),
        applies_to: json!("all"),
        audience: json!([]),
        live_commit: None,
        seen_commit: Some(B.into()),
        origin: None,
        now: now(),
    };
    assert!(matches!(
        store.put_source_guarded(&write, A, "review").await,
        Err(axle::store::StoreError::Conflict(_))
    ));
    let after = source(&*store, repo).await;
    assert_eq!(
        (
            after.policy.as_str(),
            after.mode.as_str(),
            after.seen_commit.as_deref()
        ),
        ("pin", "serve", Some(A))
    );
    // A guard that matches writes; a removed row is never re-created.
    let pinned = AgentSourceWrite {
        policy: "pin".into(),
        ..write.clone()
    };
    let saved = store.put_source_guarded(&pinned, A, "pin").await.unwrap();
    assert_eq!((saved.mode.as_str(), saved.id), ("install", read.id));
    assert_eq!(source(&*store, repo).await.mode, "install");
    store.remove_source(read.id).await.unwrap();
    assert!(matches!(
        store.put_source_guarded(&pinned, A, "pin").await,
        Err(axle::store::StoreError::Conflict(_))
    ));
    assert!(store.list_sources().await.unwrap().is_empty());
});

store_matrix!(
    re_adding_a_trusted_source_in_install_mode_is_reviewed,
    |store: Arc<dyn Store>| async move {
        let repo = "acme/skills";
        let stub = moved_auto(&*store, repo, &[(SKILL, "2", &skill("new"))]).await;
        let (saved, checked) = axle::service::sources::add(
            &*store,
            &transport(&stub),
            &format!("{repo}@main"),
            axle::service::sources::Mode::Install,
            json!("all"),
            false,
            now(),
        )
        .await
        .unwrap();
        // The poll decides under the mode being saved: install mode is always reviewed.
        assert_eq!(checked.update, Some("review"));
        assert_eq!(
            (saved.revision.as_str(), saved.mode.as_str()),
            (A, "install")
        );
        let card = open_card(store.open_pending_changes().await.unwrap(), repo);
        assert_eq!(card["kind"], "update");
        assert_eq!(card["reasons"], json!(["install mode is always reviewed"]));
    }
);

store_matrix!(
    re_adding_with_replace_narrows_where_it_applies,
    |store: Arc<dyn Store>| async move {
        let repo = "acme/skills";
        let stub = moved_auto(&*store, repo, &[(SKILL, "2", &skill("new"))]).await;
        let only = json!([uuid::Uuid::now_v7().to_string()]);
        let add = |replace| {
            let (store, stub, only) = (store.clone(), stub.clone(), only.clone());
            async move {
                axle::service::sources::add(
                    &*store,
                    &transport(&stub),
                    &format!("{repo}@main"),
                    axle::service::sources::Mode::Auto,
                    only,
                    replace,
                    now(),
                )
                .await
                .unwrap()
                .0
            }
        };
        assert_eq!(add(false).await.applies_to, json!("all"));
        assert_eq!(add(true).await.applies_to, only);
        assert_eq!(source(&*store, repo).await.applies_to, only);
    }
);

store_matrix!(a_stale_refresh_does_not_undo_a_replace, |store: Arc<
    dyn Store,
>| async move {
    let repo = "acme/skills";
    let stub = GithubStub::start().await;
    commit_files(&stub, repo, A, &[(SKILL, "1", &skill("old"))]);
    head(&stub, repo, A);
    stub.get(
        &format!("/repos/{repo}/commits?per_page=1&sha={A}"),
        vec![StubResponse::ok(json!([{ "sha": A }]))],
    );
    let live = subscribe(&*store, repo, "review").await;
    let paused = common::pausing_store::PausingStore::new(store.clone());
    let mut hold = paused.pause_at("put_source_guarded");
    // The refresh read the source while it applied to "all" ...
    let refresh = tokio::spawn({
        let (paused, t) = (paused.clone(), transport(&stub));
        async move { axle::service::sources::refresh(&*paused, &t, repo, now()).await }
    });
    hold.reached().await;
    // ... and an owner's `--replace` narrows it before the refresh saves.
    let only = json!([uuid::Uuid::now_v7().to_string()]);
    assert!(store.set_source_applies_to(live.id, &only).await.unwrap());
    hold.resume();
    let (saved, _) = refresh.await.unwrap().unwrap();
    assert_eq!(saved.applies_to, only);
    assert_eq!(source(&*store, repo).await.applies_to, only);
});

store_matrix!(
    re_adding_with_a_new_ref_supersedes_the_old_refs_cards,
    |store: Arc<dyn Store>| async move {
        let repo = "other/skills";
        let (update, _) = refresh_auto(&*store, repo, &[(SKILL, "2", &skill("new"))]).await;
        assert_eq!(update, "review", "a card for main's head B");
        // `dev` names the served commit: the new poll opens no card of its own.
        let stub = GithubStub::start().await;
        commit_files(&stub, repo, A, &[(SKILL, "1", &skill("old"))]);
        for (sha, commit) in [("dev", A), (A, A)] {
            stub.get(
                &format!("/repos/{repo}/commits?per_page=1&sha={sha}"),
                vec![StubResponse::ok(json!([{ "sha": commit }]))],
            );
        }
        let (saved, checked) = axle::service::sources::add(
            &*store,
            &transport(&stub),
            &format!("{repo}@dev"),
            axle::service::sources::Mode::Serve,
            json!("all"),
            false,
            now(),
        )
        .await
        .unwrap();
        assert_eq!(checked.update, Some("at_head"));
        assert_eq!(
            (saved.reference.as_str(), saved.revision.as_str()),
            ("dev", A)
        );
        assert!(
            store
                .open_pending_changes()
                .await
                .unwrap()
                .iter()
                .all(|c| c.subject != repo),
            "main's card no longer applies"
        );
    }
);

store_matrix!(
    a_re_add_whose_poll_fails_keeps_the_old_refs_card,
    |store: Arc<dyn Store>| async move {
        let repo = "other/skills";
        let (update, before) = refresh_auto(&*store, repo, &[(SKILL, "2", &skill("new"))]).await;
        assert_eq!(update, "review", "a card for main's head B");
        // `dev` names C: the re-add reads it, but the poll's compare fails.
        let stub = GithubStub::start().await;
        commit_files(&stub, repo, C, &[(SKILL, "3", &skill("dev"))]);
        stub.get(
            &format!("/repos/{repo}/commits?per_page=1&sha=dev"),
            vec![StubResponse::ok(json!([{ "sha": C }]))],
        );
        stub.get(
            &format!("/repos/{repo}/compare/{A}...{C}?per_page=1"),
            vec![StubResponse::status(500)],
        );
        assert!(
            axle::service::sources::add(
                &*store,
                &transport(&stub),
                &format!("{repo}@dev"),
                axle::service::sources::Mode::Serve,
                json!("all"),
                false,
                now(),
            )
            .await
            .is_err()
        );
        let card = open_card(store.open_pending_changes().await.unwrap(), repo);
        assert_eq!(
            (card["kind"].as_str(), card["to"].as_str()),
            (Some("update"), Some(B))
        );
        let after = source(&*store, repo).await;
        assert_eq!(
            (
                after.reference.as_str(),
                after.revision.as_str(),
                after.seen_commit.as_deref()
            ),
            ("main", A, before.seen_commit.as_deref())
        );
    }
);

store_matrix!(
    approving_a_card_for_a_ref_the_source_left_is_refused,
    |store: Arc<dyn Store>| async move {
        let repo = "other/skills";
        let (update, s) = refresh_auto(&*store, repo, &[(SKILL, "2", &skill("new"))]).await;
        assert_eq!(update, "review", "a card for main's head B");
        let card = store.open_pending_changes().await.unwrap().remove(0);
        assert_eq!(card.to_value.as_ref().unwrap()["ref"], "main");
        // A re-add to `dev` saved, before it supersedes main's card.
        store
            .put_source_guarded(
                &AgentSourceWrite {
                    id: s.id,
                    repo: s.repo.clone(),
                    path: s.path.clone(),
                    reference: "dev".into(),
                    revision: A.into(),
                    policy: s.policy.clone(),
                    mode: s.mode.clone(),
                    applies_to: s.applies_to.clone(),
                    audience: s.audience.clone(),
                    live_commit: None,
                    seen_commit: Some(A.into()),
                    origin: None,
                    now: now(),
                },
                A,
                &s.policy,
            )
            .await
            .unwrap();
        let refused = decide(&*store, card.id, true, "owner", now()).await;
        match refused {
            Err(axle::store::StoreError::Invalid(why)) => assert_eq!(
                why,
                "this update was for ref main; the source now follows dev"
            ),
            other => panic!("{other:?}"),
        }
        let after = source(&*store, repo).await;
        assert_eq!(
            (after.reference.as_str(), after.revision.as_str()),
            ("dev", A)
        );
        assert_eq!(
            store.open_pending_changes().await.unwrap().len(),
            1,
            "still open"
        );
    }
);

fn install_card(subject: &str, at: time::OffsetDateTime) -> axle::store::PendingChangeWrite {
    axle::store::PendingChangeWrite {
        id: uuid::Uuid::now_v7(),
        kind: "source_install".into(),
        subject: subject.into(),
        from_value: None,
        to_value: None,
        snapshot_id: None,
        created_at: at,
    }
}

/// `repo` subscribed at `rev`.
async fn subscribed_at(store: &dyn Store, repo: &str, rev: &str) -> AgentSource {
    store
        .put_source(&AgentSourceWrite {
            id: uuid::Uuid::now_v7(),
            repo: repo.into(),
            path: String::new(),
            reference: "main".into(),
            revision: rev.into(),
            policy: "review".into(),
            mode: "serve".into(),
            applies_to: json!("all"),
            audience: json!([]),
            live_commit: None,
            seen_commit: Some(rev.into()),
            origin: Some("official".into()),
            now: now(),
        })
        .await
        .unwrap()
}

fn replacing(repo: &str, source: &AgentSource, rev: &str) -> axle::store::PendingChangeReplace {
    axle::store::PendingChangeReplace {
        prefix: format!("{repo} @ "),
        source_id: source.id,
        expect_rev: rev.into(),
    }
}

store_matrix!(
    replace_pending_change_closes_only_open_cards_under_the_prefix,
    |store: Arc<dyn Store>| async move {
        let later = now() + time::Duration::minutes(5);
        let src = subscribed_at(&*store, "acme/a", B).await;
        let old = store
            .create_pending_change(&install_card(&format!("acme/a @ {A}"), now()))
            .await
            .unwrap();
        let decided = store
            .create_pending_change(&install_card(&format!("acme/a @ {C}"), now()))
            .await
            .unwrap();
        store
            .decide_pending_change(decided.id, "rejected", "owner", now())
            .await
            .unwrap();
        let same = store
            .create_pending_change(&install_card(&format!("acme/a @ {B}"), now()))
            .await
            .unwrap();
        let other_repo = store
            .create_pending_change(&install_card(&format!("acme/ab @ {A}"), now()))
            .await
            .unwrap();
        let mut other_kind = install_card(&format!("acme/a @ {A}"), now());
        other_kind.kind = KIND.into();
        let other_kind = store.create_pending_change(&other_kind).await.unwrap();
        let new = store
            .replace_pending_change(
                &install_card(&format!("acme/a @ {B}"), later),
                &replacing("acme/a", &src, B),
            )
            .await
            .unwrap()
            .expect("the source serves B");
        assert_eq!(new.id, same.id, "an open card for B is kept, not doubled");
        let open: std::collections::HashSet<_> = store
            .open_pending_changes()
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.id)
            .collect();
        let want: std::collections::HashSet<_> = [same.id, other_repo.id, other_kind.id].into();
        assert_eq!(open, want);
        let find = |commit: &'static str| {
            let store = store.clone();
            async move {
                store
                    .find_pending_change("source_install", &format!("acme/a @ {commit}"))
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        let closed = find(A).await;
        assert_eq!(closed.id, old.id);
        assert_eq!(
            (
                closed.state.as_str(),
                closed.decided_by.as_deref(),
                closed.decided_at
            ),
            ("superseded", Some("axle"), Some(later))
        );
        assert_eq!(find(C).await.state, "rejected");
    }
);

store_matrix!(
    replace_pending_change_from_a_stale_read_writes_nothing,
    |store: Arc<dyn Store>| async move {
        // The source moved to B (removed and made again) and asked for B.
        let src = subscribed_at(&*store, "acme/a", B).await;
        let b = store
            .replace_pending_change(
                &install_card(&format!("acme/a @ {B}"), now()),
                &replacing("acme/a", &src, B),
            )
            .await
            .unwrap()
            .unwrap();
        let later = now() + time::Duration::minutes(5);
        // A bootstrap that read A before the move, with the same or the old subscription.
        let gone = AgentSource {
            id: uuid::Uuid::now_v7(),
            ..src.clone()
        };
        for stale in [replacing("acme/a", &src, A), replacing("acme/a", &gone, B)] {
            let written = store
                .replace_pending_change(&install_card(&format!("acme/a @ {A}"), later), &stale)
                .await
                .unwrap();
            assert_eq!(written, None);
        }
        let open: Vec<_> = store
            .open_pending_changes()
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(open, vec![b.id], "B's card stays open");
        assert_eq!(
            store
                .find_pending_change("source_install", &format!("acme/a @ {A}"))
                .await
                .unwrap(),
            None
        );
    }
);

/// Bootstraps the official marketplace after naming `acme/market` official and then the
/// default again, with the default's head at `commit`: it is unsubscribed and back.
async fn official_moves_to(
    store: &Arc<dyn Store>,
    stub: &GithubStub,
    t: &Transport,
    commit: &str,
    at: time::OffsetDateTime,
) {
    use axle::service::sources::bootstrap_builtin_sources;
    use axle::settings::SettingScope;
    for repo in ["acme/market", OFFICIAL] {
        store
            .put_setting(
                SettingScope::User,
                "registry.official_repo",
                Some(&json!(repo)),
                "human",
                at,
            )
            .await
            .unwrap();
        if repo == OFFICIAL {
            stub.skills_repo("reyemtech/axle-plugins", commit);
        }
        bootstrap_builtin_sources(&**store, t, at).await.unwrap();
    }
}

/// The open install cards of the official marketplace.
async fn official_cards(store: &dyn Store) -> Vec<String> {
    store
        .open_pending_changes()
        .await
        .unwrap()
        .into_iter()
        .filter(|c| c.kind == "source_install" && c.subject.starts_with(OFFICIAL))
        .map(|c| c.subject)
        .collect()
}

async fn official_card(store: &dyn Store, commit: &str) -> axle::store::PendingChange {
    store
        .find_pending_change("source_install", &format!("{OFFICIAL} @ {commit}"))
        .await
        .unwrap()
        .unwrap()
}

store_matrix!(
    the_official_marketplace_moved_supersedes_its_old_install_card,
    |store: Arc<dyn Store>| async move {
        use axle::service::sources::bootstrap_builtin_sources;
        let stub = GithubStub::start().await;
        let t = transport(&stub);
        stub.skills_repo("reyemtech/axle-plugins", A);
        stub.skills_repo("acme/market", C);
        bootstrap_builtin_sources(&*store, &t, now()).await.unwrap();
        let later = now() + time::Duration::hours(1);
        official_moves_to(&store, &stub, &t, B, later).await;
        assert_eq!(
            official_cards(&*store).await,
            vec![format!("{OFFICIAL} @ {B}")]
        );
        let old = official_card(&*store, A).await;
        assert_eq!(
            (old.state.as_str(), old.decided_by.as_deref()),
            ("superseded", Some("axle"))
        );
        // Back to A: a superseded card is no answer, so A is asked again and B closes.
        official_moves_to(&store, &stub, &t, A, later + time::Duration::hours(1)).await;
        assert_eq!(
            official_cards(&*store).await,
            vec![format!("{OFFICIAL} @ {A}")]
        );
        assert_eq!(official_card(&*store, B).await.state, "superseded");
    }
);

/// The one card of `kind` for `subject`, whatever its state.
async fn card(store: &dyn Store, kind: &str, subject: &str) -> axle::store::PendingChange {
    store
        .find_pending_change(kind, subject)
        .await
        .unwrap()
        .unwrap()
}

store_matrix!(
    an_update_on_an_unapproved_official_source_is_refused,
    |store: Arc<dyn Store>| async move {
        use axle::service::sources::decide_install;
        let stub = GithubStub::start().await;
        let t = transport(&stub);
        let repo = "reyemtech/axle-plugins"; // The forge path is lower case.
        commit_files(&stub, repo, A, &[(SKILL, "1", &skill("old"))]);
        commit_files(&stub, repo, B, &[(SKILL, "2", &skill("new"))]);
        head(&stub, repo, B);
        let s = store
            .put_source(&AgentSourceWrite {
                id: uuid::Uuid::now_v7(),
                repo: OFFICIAL.into(),
                path: String::new(),
                reference: "main".into(),
                revision: A.into(),
                policy: "review".into(),
                mode: "serve".into(),
                applies_to: json!("all"),
                audience: json!([]),
                live_commit: None,
                seen_commit: Some(A.into()),
                origin: Some("official".into()),
                now: now(),
            })
            .await
            .unwrap();
        let install = store
            .create_pending_change(&install_card(&format!("{OFFICIAL} @ {A}"), now()))
            .await
            .unwrap()
            .id;
        assert_eq!(
            poll_source(&*store, &t, &s, &[], now()).await.unwrap(),
            PollOutcome::Review
        );
        let update = store
            .open_pending_changes()
            .await
            .unwrap()
            .into_iter()
            .find(|c| c.kind == KIND)
            .unwrap()
            .id;

        let err = decide(&*store, update, true, "owner", now())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("install card first"), "{err}");
        let after = source(&*store, OFFICIAL).await;
        assert_eq!((after.revision.as_str(), after.live_commit), (A, None));
        assert_eq!(card(&*store, KIND, OFFICIAL).await.state, "open");

        // Once the install is approved, the same update moves it on.
        assert!(
            decide_install(&*store, install, true, "owner", now())
                .await
                .unwrap()
        );
        assert!(decide(&*store, update, true, "owner", now()).await.unwrap());
        assert_eq!(source(&*store, OFFICIAL).await.revision, B);
    }
);

store_matrix!(
    removing_a_source_supersedes_its_open_update_card_and_install_card,
    |store: Arc<dyn Store>| async move {
        use axle::service::sources::remove_repo;
        let stub = GithubStub::start().await;
        let t = transport(&stub);
        for repo in ["acme/skills", "acme/other"] {
            commit_files(&stub, repo, A, &[(SKILL, "1", &skill("old"))]);
            commit_files(&stub, repo, B, &[(SKILL, "2", &skill("new"))]);
            head(&stub, repo, B);
            let s = subscribe(&*store, repo, "review").await;
            assert_eq!(
                poll_source(&*store, &t, &s, &[], now()).await.unwrap(),
                PollOutcome::Review
            );
        }
        store
            .create_pending_change(&install_card(&format!("acme/skills @ {A}"), now()))
            .await
            .unwrap();
        store
            .create_pending_change(&install_card(&format!("acme/other @ {A}"), now()))
            .await
            .unwrap();

        remove_repo(&*store, "acme/skills", now()).await.unwrap();
        for c in [
            card(&*store, KIND, "acme/skills").await,
            card(&*store, "source_install", &format!("acme/skills @ {A}")).await,
        ] {
            assert_eq!(
                (c.state.as_str(), c.decided_by.as_deref()),
                ("superseded", Some("axle")),
                "{}",
                c.kind
            );
        }
        // Another repository's cards stay open.
        assert_eq!(card(&*store, KIND, "acme/other").await.state, "open");
        assert_eq!(
            card(&*store, "source_install", &format!("acme/other @ {A}"))
                .await
                .state,
            "open"
        );
    }
);
