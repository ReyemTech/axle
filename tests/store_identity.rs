use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{SessionId, TokenId};
use axle::service::identity::{IdentityError, IdentityInput, IdentityService};
use axle::store::{Store, open_store};
use time::macros::datetime;

fn input(token: TokenId, project_key: Option<&str>, session: SessionId) -> IdentityInput {
    IdentityInput {
        project_key: project_key.map(str::to_string),
        folder: None,
        host: "mac".into(),
        harness: "claude-code".into(),
        session,
        token,
    }
}

store_matrix!(first_contact_creates_project_agent_session, |store: Arc<
    dyn Store,
>| async move {
    let clock = TestClock::new(datetime!(2026-11-27 9:00 UTC));
    let token = common::token(&*store).await;
    let key = "github.com/acme/platform-infra";

    let first =
        IdentityService::resolve(&*store, &clock, input(token, Some(key), SessionId::new()))
            .await
            .unwrap();
    let project = first.project.clone().expect("project created");
    assert_eq!(project.key, key);
    assert_eq!(project.display_name, "acme/platform-infra");
    assert_eq!(first.agent.project_id, Some(project.id));
    assert_eq!(first.agent.host, "mac");
    assert_eq!(first.agent.harness, "claude-code");
    assert_eq!(first.session.agent_id, first.agent.id);
    assert_eq!(first.session.started_at, datetime!(2026-11-27 9:00 UTC));

    let second =
        IdentityService::resolve(&*store, &clock, input(token, Some(key), SessionId::new()))
            .await
            .unwrap();
    assert_eq!(second.project.unwrap().id, project.id);
    assert_eq!(second.agent.id, first.agent.id);
    assert_ne!(second.session.id, first.session.id);

    let stored = store.get_session(first.session.id).await.unwrap();
    assert_eq!(stored, Some(first.session.clone()));
    assert_eq!(
        store.list_sessions(Some(project.id)).await.unwrap().len(),
        2
    );
});

store_matrix!(no_project_is_allowed, |store: Arc<dyn Store>| async move {
    let clock = TestClock::new(datetime!(2026-11-27 9:00 UTC));
    let token = common::token(&*store).await;

    let first = IdentityService::resolve(&*store, &clock, input(token, None, SessionId::new()))
        .await
        .unwrap();
    assert!(first.project.is_none());
    assert_eq!(first.agent.project_id, None);

    let second = IdentityService::resolve(&*store, &clock, input(token, None, SessionId::new()))
        .await
        .unwrap();
    assert_eq!(
        second.agent.id, first.agent.id,
        "NULL project still dedupes"
    );
    assert!(store.list_projects().await.unwrap().is_empty());
});

store_matrix!(rename_project_changes_display_only, |store: Arc<
    dyn Store,
>| async move {
    let clock = TestClock::new(datetime!(2026-11-27 9:00 UTC));
    let token = common::token(&*store).await;
    let key = "github.com/acme/platform-infra";
    let resolved =
        IdentityService::resolve(&*store, &clock, input(token, Some(key), SessionId::new()))
            .await
            .unwrap();
    let project = resolved.project.unwrap();

    store
        .rename_project(project.id, "platform-infra")
        .await
        .unwrap();

    let renamed = store.get_project_by_key(key).await.unwrap().unwrap();
    assert_eq!(renamed.id, project.id);
    assert_eq!(renamed.key, key);
    assert_eq!(renamed.display_name, "platform-infra");

    // A later first-contact upsert must not reset the human-edited name.
    IdentityService::resolve(&*store, &clock, input(token, Some(key), SessionId::new()))
        .await
        .unwrap();
    let after = store.get_project_by_key(key).await.unwrap().unwrap();
    assert_eq!(after.display_name, "platform-infra");
});

store_matrix!(resolve_same_session_is_idempotent, |store: Arc<
    dyn Store,
>| async move {
    let clock = TestClock::new(datetime!(2026-11-27 9:00 UTC));
    let token = common::token(&*store).await;
    let session = SessionId::new();
    let a = IdentityService::resolve(&*store, &clock, input(token, Some("x/y/z"), session))
        .await
        .unwrap();
    clock.advance(time::Duration::minutes(1));
    let b = IdentityService::resolve(&*store, &clock, input(token, Some("x/y/z"), session))
        .await
        .unwrap();
    assert_eq!(a.session, b.session);
});

store_matrix!(heartbeat_and_tool_call_touch_session, |store: Arc<
    dyn Store,
>| async move {
    let clock = TestClock::new(datetime!(2026-11-27 9:00 UTC));
    let token = common::token(&*store).await;
    let r = IdentityService::resolve(&*store, &clock, input(token, None, SessionId::new()))
        .await
        .unwrap();

    store
        .touch_heartbeat(r.session.id, datetime!(2026-11-27 9:00:30.123456 UTC))
        .await
        .unwrap();
    let s = store.get_session(r.session.id).await.unwrap().unwrap();
    assert_eq!(
        s.last_heartbeat_at,
        datetime!(2026-11-27 9:00:30.123456 UTC)
    );
    assert_eq!(s.last_tool_call_at, datetime!(2026-11-27 9:00 UTC));

    store
        .touch_tool_call(r.session.id, datetime!(2026-11-27 9:05 UTC))
        .await
        .unwrap();
    let s = store.get_session(r.session.id).await.unwrap().unwrap();
    assert_eq!(s.last_tool_call_at, datetime!(2026-11-27 9:05 UTC));
    assert_eq!(s.last_heartbeat_at, datetime!(2026-11-27 9:05 UTC));

    assert!(
        store
            .touch_heartbeat(SessionId::new(), clock_now())
            .await
            .is_err()
    );
});

fn clock_now() -> time::OffsetDateTime {
    datetime!(2026-11-27 10:00 UTC)
}

store_matrix!(
    list_sessions_filters_by_project,
    |store: Arc<dyn Store>| async move {
        let clock = TestClock::new(datetime!(2026-11-27 9:00 UTC));
        let token = common::token(&*store).await;
        let a = IdentityService::resolve(
            &*store,
            &clock,
            input(token, Some("h/o/a"), SessionId::new()),
        )
        .await
        .unwrap();
        IdentityService::resolve(
            &*store,
            &clock,
            input(token, Some("h/o/b"), SessionId::new()),
        )
        .await
        .unwrap();
        IdentityService::resolve(&*store, &clock, input(token, None, SessionId::new()))
            .await
            .unwrap();

        let only_a = store
            .list_sessions(a.project.as_ref().map(|p| p.id))
            .await
            .unwrap();
        assert_eq!(only_a, vec![(a.agent.clone(), a.session.clone())]);
        assert_eq!(store.list_sessions(None).await.unwrap().len(), 3);

        let keys: Vec<_> = store
            .list_projects()
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.key)
            .collect();
        assert_eq!(keys, vec!["h/o/a", "h/o/b"]);
    }
);

store_matrix!(
    session_id_reused_by_other_agent_is_rejected,
    |store: Arc<dyn Store>| async move {
        let clock = TestClock::new(datetime!(2026-11-27 9:00 UTC));
        let token = common::token(&*store).await;
        let session = SessionId::new();
        IdentityService::resolve(&*store, &clock, input(token, Some("h/o/a"), session))
            .await
            .unwrap();
        let err = IdentityService::resolve(&*store, &clock, input(token, Some("h/o/b"), session))
            .await
            .unwrap_err();
        assert!(
            matches!(err, IdentityError::SessionAgentMismatch { .. }),
            "{err}"
        );
    }
);

#[tokio::test]
async fn open_store_creates_and_reopens_sqlite_file() {
    let path = std::env::temp_dir().join(format!("axle-test-{}.db", uuid::Uuid::now_v7()));
    let backend = axle::config::Backend::from_url(&format!("sqlite://{}", path.display())).unwrap();
    let now = datetime!(2026-11-27 9:00 UTC);

    let store = open_store(&backend).await.unwrap();
    store.upsert_project("h/o/r", "o/r", now).await.unwrap();
    drop(store);

    let reopened = open_store(&backend).await.unwrap();
    assert!(
        reopened
            .get_project_by_key("h/o/r")
            .await
            .unwrap()
            .is_some()
    );
    drop(reopened);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

store_matrix!(
    session_presented_with_other_token_is_rejected,
    |store: Arc<dyn Store>| async move {
        let clock = TestClock::new(datetime!(2026-11-27 9:00 UTC));
        let token = common::token(&*store).await;
        let other = common::token(&*store).await;
        let session = SessionId::new();
        IdentityService::resolve(&*store, &clock, input(token, Some("h/o/a"), session))
            .await
            .unwrap();
        let err = IdentityService::resolve(&*store, &clock, input(other, Some("h/o/a"), session))
            .await
            .unwrap_err();
        assert!(
            matches!(err, IdentityError::SessionTokenMismatch { .. }),
            "{err}"
        );
        assert!(err.to_string().contains("token"), "{err}");
    }
);

store_matrix!(
    load_returns_resolved_session,
    |store: Arc<dyn Store>| async move {
        let clock = TestClock::new(datetime!(2026-11-27 9:00 UTC));
        let token = common::token(&*store).await;
        let r = IdentityService::resolve(
            &*store,
            &clock,
            input(token, Some("h/o/a"), SessionId::new()),
        )
        .await
        .unwrap();
        assert_eq!(
            IdentityService::load(&*store, r.session.id).await.unwrap(),
            Some(r)
        );
        assert_eq!(
            IdentityService::load(&*store, SessionId::new())
                .await
                .unwrap(),
            None
        );
    }
);

// A re-login after `axl host rename`: a bridge that still sends the old host with the new
// token lands on the renamed agent, and a new project's agent takes the current name.
store_matrix!(
    resolve_with_relogin_token_reaches_renamed_agent,
    |store: Arc<dyn Store>| async move {
        let clock = TestClock::new(datetime!(2026-11-27 9:00 UTC));
        let old = common::token(&*store).await;
        let first =
            IdentityService::resolve(&*store, &clock, input(old, Some("h/o/a"), SessionId::new()))
                .await
                .unwrap();
        store
            .rename_host(old, "macbook", datetime!(2026-11-27 9:05 UTC))
            .await
            .unwrap();
        let new = common::token(&*store).await;
        store
            .replace_token(old, &format!("test-hash-{new}"))
            .await
            .unwrap();
        // The rename folded the agent into one named `macbook`.
        let renamed = store.get_agent(first.agent.id).await.unwrap().unwrap();
        assert_eq!(renamed.host, "macbook");
        let agents = store.list_agents(100).await.unwrap().len();

        let again =
            IdentityService::resolve(&*store, &clock, input(new, Some("h/o/a"), SessionId::new()))
                .await
                .unwrap();
        assert_eq!(again.agent.id, renamed.id);
        assert_eq!(again.agent.host, "macbook");
        assert_eq!(store.list_agents(100).await.unwrap().len(), agents);

        // A project this machine never used before: its agent takes the current name, not
        // the old one the bridge still sends.
        let fresh =
            IdentityService::resolve(&*store, &clock, input(new, Some("h/o/b"), SessionId::new()))
                .await
                .unwrap();
        assert_eq!(fresh.agent.host, "macbook");
    }
);

/// Makes every insert into `agents` and `sessions` fail, so a test can prove a path
/// does not write (a BEFORE INSERT trigger fires even for `ON CONFLICT DO NOTHING`).
async fn refuse_identity_inserts(raw: &common::RawDb) {
    if raw.is_sqlite() {
        for table in ["agents", "sessions"] {
            raw.execute_raw(&format!(
                "CREATE TRIGGER no_{table}_insert BEFORE INSERT ON {table}
                 BEGIN SELECT RAISE(ABORT, 'no {table} insert'); END"
            ))
            .await
            .unwrap();
        }
    } else {
        raw.execute_raw(
            "CREATE FUNCTION no_identity_insert() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN RAISE EXCEPTION 'no % insert', TG_TABLE_NAME; END $$",
        )
        .await
        .unwrap();
        for table in ["agents", "sessions"] {
            raw.execute_raw(&format!(
                "CREATE TRIGGER no_{table}_insert BEFORE INSERT ON {table}
                 FOR EACH ROW EXECUTE FUNCTION no_identity_insert()"
            ))
            .await
            .unwrap();
        }
    }
}

store_matrix_raw!(
    known_agents_and_sessions_resolve_without_a_write,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let clock = TestClock::new(datetime!(2026-11-27 9:00 UTC));
        let token = common::token(&*store).await;
        let key = "github.com/acme/platform-infra";
        let (homed, homeless) = (SessionId::new(), SessionId::new());
        let a = IdentityService::resolve(&*store, &clock, input(token, Some(key), homed))
            .await
            .unwrap();
        let b = IdentityService::resolve(&*store, &clock, input(token, None, homeless))
            .await
            .unwrap();
        refuse_identity_inserts(&raw).await;
        clock.advance(time::Duration::minutes(1));

        // Every later request of a known session reads and returns the same rows.
        for _ in 0..3 {
            let again = IdentityService::resolve(&*store, &clock, input(token, Some(key), homed))
                .await
                .unwrap();
            assert_eq!(again, a);
            let again = IdentityService::resolve(&*store, &clock, input(token, None, homeless))
                .await
                .unwrap();
            assert_eq!(again, b);
        }
        let now = datetime!(2026-11-27 9:01 UTC);
        let project = a.project.as_ref().map(|p| p.id);
        assert_eq!(
            store
                .upsert_agent(project, "mac", "claude-code", now)
                .await
                .unwrap(),
            a.agent
        );
        assert_eq!(
            store
                .create_session(homed, a.agent.id, token, now)
                .await
                .unwrap(),
            a.session
        );

        // A new session, or a new agent, still goes to the insert (here refused).
        assert!(
            IdentityService::resolve(&*store, &clock, input(token, Some(key), SessionId::new()))
                .await
                .is_err(),
            "a first contact still inserts"
        );
        assert!(
            store
                .upsert_agent(project, "linux", "claude-code", now)
                .await
                .is_err()
        );
    }
);

store_matrix!(
    concurrent_first_contact_gives_one_agent_and_one_session,
    |store: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(datetime!(2026-11-27 9:00 UTC)));
        let token = common::token(&*store).await;
        let key = "github.com/acme/platform-infra";
        let shared = SessionId::new();
        let mut joins = Vec::new();
        for i in 0..8 {
            let (store, clock) = (store.clone(), clock.clone());
            // Half race on one session, half each bring their own: one agent either way.
            let session = if i % 2 == 0 { shared } else { SessionId::new() };
            joins.push(tokio::spawn(async move {
                IdentityService::resolve(&*store, &*clock, input(token, Some(key), session))
                    .await
                    .unwrap()
            }));
        }
        let mut got = Vec::new();
        for j in joins {
            got.push(j.await.unwrap());
        }
        let agent = got[0].agent.id;
        assert!(got.iter().all(|r| r.agent.id == agent));
        let on_shared: Vec<_> = got.iter().filter(|r| r.session.id == shared).collect();
        assert_eq!(on_shared.len(), 4);
        assert!(on_shared.iter().all(|r| r.session == on_shared[0].session));
        assert_eq!(store.list_agents(100).await.unwrap().len(), 1);
        let project = got[0].project.as_ref().unwrap().id;
        assert_eq!(store.list_sessions(Some(project)).await.unwrap().len(), 5);
    }
);

// `list_live_sessions(since)` is `list_sessions(None)` filtered to `last_heartbeat_at >=
// since`, in the same order, with hidden sessions left out as before.
store_matrix!(list_live_sessions_is_the_heartbeat_filter, |store: Arc<
    dyn Store,
>| async move {
    let clock = TestClock::new(datetime!(2026-11-27 8:00 UTC));
    let token = common::token(&*store).await;
    // One session left at 8:00 and hidden by the prune, the others heard from later.
    let hidden = IdentityService::resolve(
        &*store,
        &clock,
        input(token, Some("h/o/a"), SessionId::new()),
    )
    .await
    .unwrap();
    clock.advance(time::Duration::hours(1));
    let mut ids = Vec::new();
    for key in [Some("h/o/a"), Some("h/o/b"), None, Some("h/o/a")] {
        let r = IdentityService::resolve(&*store, &clock, input(token, key, SessionId::new()))
            .await
            .unwrap();
        ids.push(r.session.id);
    }
    store
        .touch_heartbeat(ids[1], datetime!(2026-11-27 9:30 UTC))
        .await
        .unwrap();
    store
        .touch_heartbeat(ids[2], datetime!(2026-11-27 10:00 UTC))
        .await
        .unwrap();
    let pruned = store
        .prune_idle_sessions(
            datetime!(2026-11-27 8:30 UTC),
            datetime!(2026-11-20 0:00 UTC),
            datetime!(2026-11-27 10:00 UTC),
        )
        .await
        .unwrap();
    assert_eq!(pruned.hidden, 1);

    let all = store.list_sessions(None).await.unwrap();
    assert!(!all.iter().any(|(_, s)| s.id == hidden.session.id));
    for since in [
        datetime!(2026-11-27 7:00 UTC),
        datetime!(2026-11-27 9:00 UTC),
        datetime!(2026-11-27 9:15 UTC),
        datetime!(2026-11-27 9:30 UTC),
        datetime!(2026-11-27 10:00 UTC),
        datetime!(2026-11-27 10:01 UTC),
    ] {
        let want: Vec<_> = all
            .iter()
            .filter(|(_, s)| s.last_heartbeat_at >= since)
            .cloned()
            .collect();
        assert_eq!(
            store.list_live_sessions(since).await.unwrap(),
            want,
            "since {since}"
        );
    }
    assert_eq!(
        store
            .list_live_sessions(datetime!(2026-11-27 9:15 UTC))
            .await
            .unwrap()
            .len(),
        2
    );
});

// The models a harness reports land on its agent; the newest report of each host and
// harness is read back, whichever project's agent sent it.
store_matrix!(
    reported_models_read_back_newest_per_host_and_harness,
    |store: Arc<dyn Store>| async move {
        use axle::store::ReportedModel;
        let t0 = datetime!(2026-12-17 9:00 UTC);
        assert!(store.reported_models().await.unwrap().is_empty());
        let a = store
            .upsert_project("github.com/acme/a", "a", t0)
            .await
            .unwrap();
        let b = store
            .upsert_project("github.com/acme/b", "b", t0)
            .await
            .unwrap();
        let codex_a = store
            .upsert_agent(Some(a.id), "mac", "codex", t0)
            .await
            .unwrap();
        let codex_b = store
            .upsert_agent(Some(b.id), "mac", "codex", t0)
            .await
            .unwrap();
        let claude = store
            .upsert_agent(Some(a.id), "mac", "claude-code", t0)
            .await
            .unwrap();
        let model = |id: &str, is_default, resolved: Option<&str>| ReportedModel {
            id: id.into(),
            display_name: format!("{id} name"),
            resolved: resolved.map(str::to_string),
            is_default,
        };
        let old = vec![model("gpt-old", true, None)];
        let new = vec![model("gpt-new", true, None), model("gpt-mini", false, None)];
        store.put_agent_models(codex_a.id, &old, t0).await.unwrap();
        store
            .put_agent_models(codex_b.id, &new, t0 + time::Duration::minutes(5))
            .await
            .unwrap();
        let fable = vec![model("fable", false, Some("claude-fable-5-2"))];
        store.put_agent_models(claude.id, &fable, t0).await.unwrap();
        let got = store.reported_models().await.unwrap();
        let rows: Vec<_> = got
            .iter()
            .map(|h| (h.host.as_str(), h.harness.as_str(), h.models.clone()))
            .collect();
        assert_eq!(
            rows,
            [("mac", "claude-code", fable), ("mac", "codex", new.clone())]
        );
        assert_eq!(got[1].reported_at, t0 + time::Duration::minutes(5));
        // A new report replaces the agent's last one.
        store
            .put_agent_models(codex_b.id, &old, t0 + time::Duration::minutes(9))
            .await
            .unwrap();
        assert_eq!(store.reported_models().await.unwrap()[1].models, old);
    }
);

store_matrix!(
    session_bundle_rev_is_recorded,
    |store: Arc<dyn Store>| async move {
        let clock = TestClock::new(datetime!(2026-11-27 9:00 UTC));
        let token = common::token(&*store).await;
        let r = IdentityService::resolve(
            &*store,
            &clock,
            input(
                token,
                Some("github.com/acme/platform-infra"),
                SessionId::new(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(r.session.bundle_rev, None);
        for rev in ["0123456789abcdef", "fedcba9876543210"] {
            store
                .set_session_bundle_rev(r.session.id, rev)
                .await
                .unwrap();
            let s = store.get_session(r.session.id).await.unwrap().unwrap();
            assert_eq!(s.bundle_rev.as_deref(), Some(rev));
        }
        assert!(matches!(
            store.set_session_bundle_rev(SessionId::new(), "x").await,
            Err(axle::store::StoreError::NotFound("session"))
        ));
    }
);
