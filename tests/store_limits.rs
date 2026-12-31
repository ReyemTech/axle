//! `account_limits`: the latest harness rate-limit reading per account and window.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::SessionId;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::store::{
    AccountKey, LimitKind, LimitReport, LimitSource, LimitStop, LimitStopReport, LimitWindow,
    ModelFamily, Store,
};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-01 12:00 UTC);

async fn session(store: &Arc<dyn Store>, host: &str, harness: &str) -> Resolved {
    IdentityService::resolve(
        &**store,
        &TestClock::new(T0),
        IdentityInput {
            project_key: Some("github.com/acme/a".into()),
            host: host.into(),
            harness: harness.into(),
            session: SessionId::new(),
            token: common::token(&**store).await,
            folder: None,
        },
    )
    .await
    .unwrap()
}

fn key(host: &str, harness: &str, account: &str) -> AccountKey {
    AccountKey {
        host: host.into(),
        harness: harness.into(),
        account_ref: account.into(),
    }
}

fn window(minutes: i64, used: f64) -> LimitWindow {
    LimitWindow {
        minutes,
        used_percent: used,
        resets_at: Some(T0 + Duration::hours(3)),
    }
}

fn report(
    s: &Resolved,
    account: &str,
    observed: OffsetDateTime,
    windows: Vec<LimitWindow>,
) -> LimitReport {
    LimitReport {
        account_name: None,
        key: key(&s.agent.host, &s.agent.harness, account),
        source: LimitSource::CodexAppServer,
        plan: Some("prolite".into()),
        session: s.session.id,
        observed_at: observed,
        received_at: observed + Duration::seconds(1),
        windows,
    }
}

store_matrix!(
    limits_upsert_moves_forward_only,
    |store: Arc<dyn Store>| async move {
        let s = session(&store, "mbp", "codex").await;
        let first = report(&s, "default", T0, vec![window(10080, 30.0)]);
        assert_eq!(store.record_account_limits(&first).await.unwrap(), 1);
        // An older reading leaves the row as it is.
        let older = report(
            &s,
            "default",
            T0 - Duration::minutes(1),
            vec![window(10080, 90.0)],
        );
        assert_eq!(store.record_account_limits(&older).await.unwrap(), 0);
        // So does the same instant again.
        assert_eq!(store.record_account_limits(&first).await.unwrap(), 0);
        let rows = store.account_limits(None).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].window.used_percent, 30.0);
        assert_eq!(rows[0].observed_at, T0);
        // A newer one replaces it, every field.
        let mut newer = report(
            &s,
            "default",
            T0 + Duration::minutes(1),
            vec![LimitWindow {
                minutes: 10080,
                used_percent: 34.5,
                resets_at: None,
            }],
        );
        newer.plan = None;
        newer.source = LimitSource::CodexRollout;
        assert_eq!(store.record_account_limits(&newer).await.unwrap(), 1);
        let row = store.account_limits(None).await.unwrap().remove(0);
        assert_eq!(row.key, key("mbp", "codex", "default"));
        assert_eq!(row.window, newer.windows[0]);
        assert_eq!(row.plan, None);
        assert_eq!(row.source, LimitSource::CodexRollout);
        assert_eq!(row.session, Some(s.session.id));
        assert_eq!(row.observed_at, newer.observed_at);
        assert_eq!(row.received_at, newer.received_at);
    }
);

store_matrix!(
    limit_stop_is_idempotent_due_and_cancellable,
    |store: Arc<dyn Store>| async move {
        let s = session(&store, "mbp", "claude-code").await;
        let reset = T0 + Duration::hours(2);
        let report = LimitStopReport {
            account_name: None,
            id: "stop-one".into(),
            chain_id: "session-opus-weekly".into(),
            key: key("mbp", "claude-code", "default"),
            session: s.session.id,
            stop: LimitStop {
                kind: LimitKind::ModelWeekly,
                model: Some(ModelFamily::Opus),
                resets_at: Some(reset),
            },
            observed_at: T0,
            cooldown_until: reset,
            continue_at: Some(reset),
            chain_count: 1,
        };
        let first = store.record_limit_stop(&report).await.unwrap();
        let replay = store.record_limit_stop(&report).await.unwrap();
        assert_eq!(first.id, replay.id);
        assert_eq!(first.stop, report.stop);
        assert_eq!(
            store
                .limit_waits_for_session(s.session.id)
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(store.due_limit_continues(T0, 10).await.unwrap().is_empty());
        assert_eq!(store.due_limit_continues(reset, 10).await.unwrap().len(), 1);
        assert!(
            store
                .cancel_limit_continue(s.session.id, "stop-one", reset - Duration::minutes(1))
                .await
                .unwrap()
        );
        assert!(
            store
                .due_limit_continues(reset, 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            !store
                .cancel_limit_continue(s.session.id, "stop-one", reset)
                .await
                .unwrap()
        );
        let weekly_reset = T0 + Duration::days(7);
        let weekly = LimitStopReport {
            account_name: None,
            id: "stop-weekly-future".into(),
            chain_id: "session-weekly".into(),
            stop: LimitStop {
                kind: LimitKind::Weekly,
                model: None,
                resets_at: Some(weekly_reset),
            },
            cooldown_until: weekly_reset,
            continue_at: Some(weekly_reset),
            ..report
        };
        store.record_limit_stop(&weekly).await.unwrap();
        assert_eq!(
            store
                .due_limit_continues(weekly_reset, 10)
                .await
                .unwrap()
                .len(),
            1,
            "a continuation scheduled from a fresh weekly stop survives beyond 24 hours"
        );
    }
);

store_matrix!(
    limits_one_row_per_window,
    |store: Arc<dyn Store>| async move {
        let s = session(&store, "mbp", "claude-code").await;
        let other = session(&store, "studio", "claude-code").await;
        let r = report(
            &s,
            "3f9a3f9a3f9a3f9a",
            T0,
            vec![window(300, 62.0), window(10080, 81.0), window(1440, 5.0)],
        );
        assert_eq!(store.record_account_limits(&r).await.unwrap(), 3);
        store
            .record_account_limits(&report(&other, "default", T0, vec![window(300, 1.0)]))
            .await
            .unwrap();
        let rows = store.account_limits(None).await.unwrap();
        let got: Vec<_> = rows
            .iter()
            .map(|l| (l.key.host.as_str(), l.window.minutes, l.window.used_percent))
            .collect();
        assert_eq!(
            got,
            vec![
                ("mbp", 300, 62.0),
                ("mbp", 1440, 5.0),
                ("mbp", 10080, 81.0),
                ("studio", 300, 1.0)
            ]
        );
        // One host only.
        let studio = store.account_limits(Some("studio")).await.unwrap();
        assert_eq!(studio.len(), 1);
        assert_eq!(studio[0].key, key("studio", "claude-code", "default"));
    }
);

store_matrix!(
    session_accounts_last_reported,
    |store: Arc<dyn Store>| async move {
        let a = session(&store, "mbp", "claude-code").await;
        let b = session(&store, "mbp", "claude-code").await;
        let quiet = session(&store, "mbp", "claude-code").await;
        store
            .record_account_limits(&report(&a, "aaaaaaaaaaaaaaaa", T0, vec![window(300, 1.0)]))
            .await
            .unwrap();
        store
            .record_account_limits(&report(&b, "bbbbbbbbbbbbbbbb", T0, vec![window(300, 2.0)]))
            .await
            .unwrap();
        // `a` later reports the other account: it uses the one it reported last.
        store
            .record_account_limits(&report(
                &a,
                "cccccccccccccccc",
                T0 + Duration::minutes(5),
                vec![window(10080, 3.0)],
            ))
            .await
            .unwrap();
        let got = store
            .session_accounts(&[a.session.id, b.session.id, quiet.session.id])
            .await
            .unwrap();
        assert_eq!(
            got,
            vec![
                (a.session.id, key("mbp", "claude-code", "cccccccccccccccc")),
                (b.session.id, key("mbp", "claude-code", "bbbbbbbbbbbbbbbb")),
            ]
        );
        assert!(store.session_accounts(&[]).await.unwrap().is_empty());
    }
);

store_matrix!(limits_sweep, |store: Arc<dyn Store>| async move {
    let s = session(&store, "mbp", "codex").await;
    store
        .record_account_limits(&report(
            &s,
            "old",
            T0 - Duration::days(9),
            vec![window(300, 1.0)],
        ))
        .await
        .unwrap();
    store
        .record_account_limits(&report(&s, "new", T0, vec![window(300, 1.0)]))
        .await
        .unwrap();
    assert_eq!(
        store
            .sweep_account_limits(T0 - Duration::days(8))
            .await
            .unwrap(),
        1
    );
    let left = store.account_limits(None).await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].key.account_ref, "new");
});

store_matrix!(session_binding_survives_another_reporter, |store: Arc<
    dyn Store,
>| async move {
    // Two sessions on one machine use the same account; the second refreshes its windows.
    let a = session(&store, "mbp", "claude-code").await;
    let b = session(&store, "mbp", "claude-code").await;
    let acct = "aaaaaaaaaaaaaaaa";
    store
        .record_account_limits(&report(&a, acct, T0, vec![window(300, 1.0)]))
        .await
        .unwrap();
    store
        .record_account_limits(&report(
            &b,
            acct,
            T0 + Duration::minutes(1),
            vec![window(300, 2.0)],
        ))
        .await
        .unwrap();
    let got = store
        .session_accounts(&[a.session.id, b.session.id])
        .await
        .unwrap();
    assert_eq!(
        got,
        vec![
            (a.session.id, key("mbp", "claude-code", acct)),
            (b.session.id, key("mbp", "claude-code", acct)),
        ]
    );
    // A report that writes no window (no newer than the stored one) still binds its session.
    let c = session(&store, "mbp", "claude-code").await;
    assert_eq!(
        store
            .record_account_limits(&report(&c, acct, T0, vec![window(300, 1.0)]))
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        store.session_accounts(&[c.session.id]).await.unwrap(),
        vec![(c.session.id, key("mbp", "claude-code", acct))]
    );
    // The sweep drops old bindings with old readings.
    store
        .sweep_account_limits(T0 + Duration::days(9))
        .await
        .unwrap();
    assert!(
        store
            .session_accounts(&[a.session.id, b.session.id, c.session.id])
            .await
            .unwrap()
            .is_empty()
    );
});

// One Codex login is reported two ways: the app-server names its account (hashed), a rollout
// names none (`default`). Both must land on one account.

store_matrix!(default_reading_joins_the_known_account, |store: Arc<
    dyn Store,
>| async move {
    let app = session(&store, "mbp", "codex").await;
    let rollout = session(&store, "mbp", "codex").await;
    let known = "3f9a3f9a3f9a3f9a";
    store
        .record_account_limits(&report(&app, known, T0, vec![window(10080, 90.0)]))
        .await
        .unwrap();
    let written = store
        .record_account_limits(&report(
            &rollout,
            "default",
            T0 + Duration::minutes(1),
            vec![window(10080, 91.0)],
        ))
        .await
        .unwrap();
    assert_eq!(written, 1);
    let rows = store.account_limits(Some("mbp")).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].key.account_ref, known);
    assert_eq!(rows[0].window.used_percent, 91.0);
    assert_eq!(
        store.session_accounts(&[rollout.session.id]).await.unwrap(),
        vec![(rollout.session.id, key("mbp", "codex", known))]
    );
});

store_matrix!(known_account_absorbs_earlier_default, |store: Arc<
    dyn Store,
>| async move {
    let rollout = session(&store, "mbp", "codex").await;
    let app = session(&store, "mbp", "codex").await;
    let other_host = session(&store, "studio", "codex").await;
    store
        .record_account_limits(&report(&rollout, "default", T0, vec![window(10080, 10.0)]))
        .await
        .unwrap();
    store
        .record_account_limits(&report(
            &other_host,
            "default",
            T0,
            vec![window(10080, 5.0)],
        ))
        .await
        .unwrap();
    let known = "3f9a3f9a3f9a3f9a";
    store
        .record_account_limits(&report(
            &app,
            known,
            T0 + Duration::minutes(1),
            vec![window(10080, 90.0)],
        ))
        .await
        .unwrap();
    // On this host only the named account is left, and the rollout session moved to it.
    let mbp = store.account_limits(Some("mbp")).await.unwrap();
    assert_eq!(
        mbp.iter()
            .map(|l| (l.key.account_ref.as_str(), l.window.used_percent))
            .collect::<Vec<_>>(),
        vec![(known, 90.0)]
    );
    assert_eq!(
        store.session_accounts(&[rollout.session.id]).await.unwrap(),
        vec![(rollout.session.id, key("mbp", "codex", known))]
    );
    // Another machine's `default` is its own login, untouched.
    let studio = store.account_limits(Some("studio")).await.unwrap();
    assert_eq!(studio.len(), 1);
    assert_eq!(studio[0].key.account_ref, "default");
});

store_matrix!(
    default_stays_apart_when_several_accounts_are_known,
    |store: Arc<dyn Store>| async move {
        let a = session(&store, "mbp", "codex").await;
        let b = session(&store, "mbp", "codex").await;
        let c = session(&store, "mbp", "codex").await;
        for (s, acct) in [(&a, "aaaaaaaaaaaaaaaa"), (&b, "bbbbbbbbbbbbbbbb")] {
            store
                .record_account_limits(&report(s, acct, T0, vec![window(10080, 1.0)]))
                .await
                .unwrap();
        }
        // Which of the two a rollout is cannot be told: it stays `default`.
        store
            .record_account_limits(&report(
                &c,
                "default",
                T0 + Duration::minutes(1),
                vec![window(10080, 2.0)],
            ))
            .await
            .unwrap();
        let refs: Vec<String> = store
            .account_limits(Some("mbp"))
            .await
            .unwrap()
            .into_iter()
            .map(|l| l.key.account_ref)
            .collect();
        assert_eq!(refs, ["aaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbb", "default"]);
    }
);

store_matrix!(named_reading_keeps_a_newer_default, |store: Arc<
    dyn Store,
>| async move {
    // A rollout reported the login at 90% at 12:01 (as `default`); the app-server's reading
    // of 10%, taken at 12:00, arrives late. The newer number must survive the merge.
    let rollout = session(&store, "mbp", "codex").await;
    let app = session(&store, "mbp", "codex").await;
    store
        .record_account_limits(&report(
            &rollout,
            "default",
            T0 + Duration::minutes(1),
            vec![window(300, 90.0)],
        ))
        .await
        .unwrap();
    let known = "3f9a3f9a3f9a3f9a";
    store
        .record_account_limits(&report(&app, known, T0, vec![window(300, 10.0)]))
        .await
        .unwrap();
    let rows = store.account_limits(Some("mbp")).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].key.account_ref, known);
    assert_eq!(rows[0].window.used_percent, 90.0);
    assert_eq!(rows[0].observed_at, T0 + Duration::minutes(1));
});

store_matrix!(
    default_kept_when_its_account_cannot_be_told,
    |store: Arc<dyn Store>| async move {
        let a = session(&store, "mbp", "codex").await;
        let b = session(&store, "mbp", "codex").await;
        let rollout = session(&store, "mbp", "codex").await;
        store
            .record_account_limits(&report(&rollout, "default", T0, vec![window(300, 50.0)]))
            .await
            .unwrap();
        store
            .record_account_limits(&report(&a, "aaaaaaaaaaaaaaaa", T0, vec![window(300, 1.0)]))
            .await
            .unwrap();
        // A second named account: the `default` reading cannot be told to belong to either.
        store
            .record_account_limits(&report(&b, "bbbbbbbbbbbbbbbb", T0, vec![window(300, 2.0)]))
            .await
            .unwrap();
        let refs: Vec<String> = store
            .account_limits(Some("mbp"))
            .await
            .unwrap()
            .into_iter()
            .map(|l| l.key.account_ref)
            .collect();
        // The first named account took the `default` reading over (it was the only one then);
        // the second leaves what is there alone.
        assert_eq!(refs, ["aaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbb"]);
        assert_eq!(
            store
                .account_limits(Some("mbp"))
                .await
                .unwrap()
                .iter()
                .find(|l| l.key.account_ref == "aaaaaaaaaaaaaaaa")
                .unwrap()
                .window
                .used_percent,
            1.0
        );
    }
);

store_matrix!(
    concurrent_identities_keep_the_newest_reading,
    |store: Arc<dyn Store>| async move {
        // A newer `default` (rollout) reading and an older named (app-server) one for the same
        // login race each other: whatever order they commit in, the newest number survives.
        for i in 0..25 {
            let host = format!("host-{i}");
            let rollout = session(&store, &host, "codex").await;
            let app = session(&store, &host, "codex").await;
            let named = "3f9a3f9a3f9a3f9a";
            // The named account is already known on this host.
            store
                .record_account_limits(&report(
                    &app,
                    named,
                    T0 - Duration::minutes(5),
                    vec![window(300, 1.0)],
                ))
                .await
                .unwrap();
            let newer = report(
                &rollout,
                "default",
                T0 + Duration::minutes(2),
                vec![window(300, 90.0)],
            );
            let older = report(
                &app,
                named,
                T0 + Duration::minutes(1),
                vec![window(300, 10.0)],
            );
            let (s1, s2) = (store.clone(), store.clone());
            let (a, b) = tokio::join!(
                tokio::spawn(async move { s1.record_account_limits(&newer).await }),
                tokio::spawn(async move { s2.record_account_limits(&older).await }),
            );
            a.unwrap().unwrap();
            b.unwrap().unwrap();
            let rows = store.account_limits(Some(&host)).await.unwrap();
            assert_eq!(rows.len(), 1, "{host}: {rows:?}");
            assert_eq!(rows[0].window.used_percent, 90.0, "{host}: {rows:?}");
        }
    }
);

// Deleting a session nulls the readings' `session_id` and nothing else: on Postgres the
// composite `(scope_id, session_id)` key names its column (`SET NULL (session_id)`), so the
// row keeps its scope (a bare SET NULL would null `scope_id`, which is NOT NULL, and the
// delete would fail). No store path deletes a session, so the test does it raw.
store_matrix_raw!(
    set_null_keeps_scope,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let s = session(&store, "mbp", "codex").await;
        let reading = report(&s, "default", T0, vec![window(300, 40.0)]);
        assert_eq!(store.record_account_limits(&reading).await.unwrap(), 1);
        let id = s.session.id;
        let default_scope = "(SELECT id FROM scopes WHERE name = 'default')";
        for table in ["session_tools", "session_runtime"] {
            raw.execute(&format!("DELETE FROM {table} WHERE session_id = '{id}'"))
                .await;
        }
        raw.execute(&format!("DELETE FROM sessions WHERE id = '{id}'"))
            .await;
        assert_eq!(
            raw.count(&format!(
                "SELECT COUNT(*) FROM account_limits
                  WHERE session_id IS NULL AND scope_id = {default_scope}"
            ))
            .await,
            1
        );
        assert_eq!(
            raw.count(&format!(
                "SELECT COUNT(*) FROM session_limit_accounts WHERE session_id = '{id}'"
            ))
            .await,
            0
        );
        let rows = store.account_limits(Some("mbp")).await.unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].window.used_percent, 40.0);
    }
);

// `axl account`: two named accounts of one harness on one machine report under refs of
// their own (`accounts::Running::account_ref`); a leftover `default` row must not merge
// either into the other or into itself.
store_matrix!(two_named_accounts_on_one_host_stay_apart, |store: Arc<
    dyn Store,
>| async move {
    let work = session(&store, "mbp", "claude-code").await;
    let personal = session(&store, "mbp", "claude-code").await;
    let stale = session(&store, "mbp", "claude-code").await;
    let r = |n: &str| axle::usage::limits::account_ref(Some(&format!("axl-account:claude:{n}")));
    let (w, p) = (r("work"), r("personal"));
    store
        .record_account_limits(&report(
            &work,
            &w,
            T0,
            vec![window(300, 95.0), window(10080, 60.0)],
        ))
        .await
        .unwrap();
    store
        .record_account_limits(&report(&personal, &p, T0, vec![window(300, 5.0)]))
        .await
        .unwrap();
    store
        .record_account_limits(&report(
            &stale,
            "default",
            T0 - Duration::hours(1),
            vec![window(300, 50.0)],
        ))
        .await
        .unwrap();
    let mut rows: Vec<(String, i64, f64)> = store
        .account_limits(Some("mbp"))
        .await
        .unwrap()
        .into_iter()
        .map(|l| (l.key.account_ref, l.window.minutes, l.window.used_percent))
        .collect();
    rows.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mut want = vec![
        (w.clone(), 300, 95.0),
        (w.clone(), 10080, 60.0),
        (p.clone(), 300, 5.0),
        ("default".to_string(), 300, 50.0),
    ];
    want.sort_by(|a, b| a.partial_cmp(b).unwrap());
    assert_eq!(rows, want);
    assert_eq!(
        store
            .session_accounts(&[work.session.id, personal.session.id])
            .await
            .unwrap(),
        vec![
            (work.session.id, key("mbp", "claude-code", &w)),
            (personal.session.id, key("mbp", "claude-code", &p)),
        ]
    );
});

store_matrix!(
    session_account_name_round_trips,
    |store: Arc<dyn Store>| async move {
        let s = session(&store, "mbp", "codex").await;
        let named = |observed, name: Option<&str>| LimitReport {
            account_name: name.map(str::to_string),
            ..report(&s, "default", observed, vec![window(300, 10.0)])
        };
        let name_of = || async {
            let got = store.get_sessions(&[s.session.id]).await.unwrap();
            got[0].account_name.clone()
        };
        let row_name = || async {
            store.account_limits(Some("mbp")).await.unwrap()[0]
                .account_name
                .clone()
        };
        assert_eq!(name_of().await, None, "no reading yet");
        store
            .record_account_limits(&named(T0, Some("work")))
            .await
            .unwrap();
        assert_eq!(name_of().await.as_deref(), Some("work"));
        assert_eq!(row_name().await.as_deref(), Some("work"));
        // An older reading under another name changes neither.
        store
            .record_account_limits(&named(T0 - Duration::minutes(5), Some("old")))
            .await
            .unwrap();
        assert_eq!(name_of().await.as_deref(), Some("work"));
        assert_eq!(row_name().await.as_deref(), Some("work"));
        // A newer reading of the normal login clears it.
        store
            .record_account_limits(&named(T0 + Duration::minutes(5), None))
            .await
            .unwrap();
        assert_eq!(name_of().await, None);
        assert_eq!(row_name().await, None);
    }
);

store_matrix!(stop_only_report_sets_session_account_name, |store: Arc<
    dyn Store,
>| async move {
    let s = session(&store, "mbp", "claude-code").await;
    let stop = |id: &str, observed, name: Option<&str>| LimitStopReport {
        account_name: name.map(str::to_string),
        id: id.into(),
        chain_id: format!("chain-{id}"),
        key: key("mbp", "claude-code", "default"),
        session: s.session.id,
        stop: LimitStop {
            kind: LimitKind::FiveHour,
            model: None,
            resets_at: None,
        },
        observed_at: observed,
        cooldown_until: observed + Duration::hours(5),
        continue_at: None,
        chain_count: 1,
    };
    let name_of = || async {
        store.get_sessions(&[s.session.id]).await.unwrap()[0]
            .account_name
            .clone()
    };
    // A session whose only report is a stop is labelled by it.
    store
        .record_limit_stop(&stop("a", T0, Some("work")))
        .await
        .unwrap();
    assert_eq!(name_of().await.as_deref(), Some("work"));
    // A newer window reading binds the session; an older stop does not undo it.
    let reading = LimitReport {
        account_name: Some("personal".into()),
        ..report(
            &s,
            "default",
            T0 + Duration::minutes(10),
            vec![window(300, 10.0)],
        )
    };
    store.record_account_limits(&reading).await.unwrap();
    store
        .record_limit_stop(&stop("b", T0 + Duration::minutes(5), Some("work")))
        .await
        .unwrap();
    assert_eq!(name_of().await.as_deref(), Some("personal"));
    // A replayed stop changes nothing; a newer stop of the normal login clears it.
    store
        .record_limit_stop(&stop("a", T0, Some("work")))
        .await
        .unwrap();
    assert_eq!(name_of().await.as_deref(), Some("personal"));
    store
        .record_limit_stop(&stop("c", T0 + Duration::minutes(20), None))
        .await
        .unwrap();
    assert_eq!(name_of().await, None);
});
