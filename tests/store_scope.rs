use crate::common;

use std::sync::Arc;

use axle::config::Backend;
use axle::domain::{EnrollmentId, EnrollmentKind, ScopeId, ScopeState, TokenId};
use axle::store::{
    DEFAULT_SCOPE_NAME, DeliveryHook, Isolation, NewEnrollment, NewToken, PollOutcome,
    ScopeKeyKind, Store, StoreError, open_storage, open_store,
};
use time::Duration;
use time::macros::datetime;

backend_matrix!(
    open_store_is_the_only_scope,
    |backend: Backend| async move {
        let now = datetime!(2026-11-30 9:00 UTC);
        let store = open_store(&backend).await.unwrap();
        let storage = open_storage(&backend).await.unwrap();

        // The database holds one scope, named `default`.
        let scopes = storage.list_scopes(None, 10).await.unwrap();
        assert_eq!(scopes.len(), 1);
        let info = storage
            .scope_by_name(DEFAULT_SCOPE_NAME)
            .await
            .unwrap()
            .expect("the default scope");
        assert_eq!(scopes[0], info);
        assert_eq!(info.state, ScopeState::Active);
        assert!(storage.scope_by_name("other").await.unwrap().is_none());
        assert!(
            storage
                .list_scopes(Some(info.id), 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(storage.list_scopes(None, 0).await.unwrap().is_empty());
        let scoped = storage.scope(info.id).await.unwrap().expect("its store");
        assert!(storage.scope(ScopeId::new()).await.unwrap().is_none());

        // `open_store` and the scope's handle see the same rows, both ways.
        let project = store
            .upsert_project("github.com/acme/one", "one", now)
            .await
            .unwrap();
        assert_eq!(
            scoped.get_project(project.id).await.unwrap().as_ref(),
            Some(&project)
        );
        let token = TokenId::new();
        scoped
            .insert_token(token, "ci", "hash-ci", now)
            .await
            .unwrap();
        let tokens = store.list_tokens().await.unwrap();
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].id, token);

        // Keys the database holds map to the scope; unknown ones to nothing.
        store
            .insert_enrollment(&NewEnrollment {
                id: EnrollmentId::new(),
                kind: EnrollmentKind::Device,
                purpose: axle::domain::EnrollmentPurpose::Agent,
                secret_hash: "hash-secret",
                user_code_hash: Some("hash-user-code"),
                label: "laptop",
                host: "laptop",
                requester_ip: None,
                now,
                expires_at: now + Duration::minutes(10),
            })
            .await
            .unwrap();
        for (kind, hash) in [
            (ScopeKeyKind::Token, "hash-ci"),
            (ScopeKeyKind::EnrollSecret, "hash-secret"),
            (ScopeKeyKind::EnrollUserCode, "hash-user-code"),
        ] {
            assert_eq!(
                storage.scope_of_key(kind, hash).await.unwrap(),
                Some(info.id),
                "{kind:?}"
            );
            assert_eq!(storage.scope_of_key(kind, "unknown").await.unwrap(), None);
        }
        assert_eq!(
            storage
                .scope_of_key(ScopeKeyKind::Hook, "unknown")
                .await
                .unwrap(),
            None
        );

        // A second scope is refused: SQLite holds one; these tests connect to Postgres as a
        // superuser, which bypasses row-level security.
        assert_second_refused(&backend, storage.create_scope("second", now).await);
        assert_eq!(storage.list_scopes(None, 10).await.unwrap().len(), 1);

        match (&backend, storage.isolation().await.unwrap()) {
            (Backend::Sqlite(_), isolation) => assert_eq!(isolation, Isolation::Enforced),
            // The tests connect as the server's owner role; whichever it is, the answer holds
            // its name when it bypasses.
            (Backend::Postgres(_), Isolation::Bypassed { role }) => assert!(!role.is_empty()),
            (Backend::Postgres(_), Isolation::Enforced) => {}
        }
    }
);

// ---------------------------------------------------------------- the scopes table

/// The scoped tables (every data table) and the unscoped ones, as the migrations leave them.
const UNSCOPED: [&str; 12] = [
    "scopes",
    "scope_keys",
    "token_grants",
    "tokens",
    "leader_heartbeat",
    "_sqlx_migrations",
    "sqlite_sequence",
    "messages_fts",
    "messages_fts_config",
    "messages_fts_data",
    "messages_fts_docsize",
    "messages_fts_idx",
];

/// The default scope's id, as text.
async fn default_scope(raw: &common::RawDb) -> String {
    raw.text("SELECT CAST(id AS TEXT) FROM scopes WHERE name = 'default'")
        .await
}

store_matrix_raw!(
    migrate_creates_default_scope,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let now = datetime!(2026-12-04 9:00 UTC);
        assert_eq!(raw.count("SELECT COUNT(*) FROM scopes").await, 1);
        let id = default_scope(&raw).await;
        let uuid = uuid::Uuid::parse_str(&id).expect("a uuid");
        assert_eq!(uuid.get_version_num(), 7, "{id}");
        // Its timestamp is the migration's clock: recent, not the epoch.
        let (secs, _) = uuid.get_timestamp().expect("a v7 timestamp").to_unix();
        assert!(secs > 1_700_000_000, "{id}");
        assert_eq!(
            raw.text("SELECT state FROM scopes WHERE name = 'default'")
                .await,
            "active"
        );

        // The store's handle is bound to it: what it writes carries its id.
        store
            .upsert_project("github.com/acme/scoped", "scoped", now)
            .await
            .unwrap();
        assert_eq!(
            raw.count(&format!(
                "SELECT COUNT(*) FROM projects WHERE CAST(scope_id AS TEXT) = '{id}'"
            ))
            .await,
            1
        );
    }
);

backend_matrix!(second_scope_refused, |backend: Backend| async move {
    let storage = open_storage(&backend).await.unwrap();
    let now = datetime!(2026-12-04 9:00 UTC);
    assert_second_refused(&backend, storage.create_scope("second", now).await);
    assert_eq!(storage.list_scopes(None, 10).await.unwrap().len(), 1);
});

/// SQLite refuses a second scope; so does Postgres under the tests' superuser.
fn assert_second_refused(backend: &Backend, created: Result<axle::domain::ScopeInfo, StoreError>) {
    match backend {
        Backend::Sqlite(_) => assert!(
            matches!(created, Err(StoreError::SingleScope)),
            "{created:?}"
        ),
        Backend::Postgres(_) => assert!(
            matches!(created, Err(StoreError::IsolationBypassed { .. })),
            "{created:?}"
        ),
    }
}

backend_matrix!(scope_keys_follow_tokens, |backend: Backend| async move {
    let now = datetime!(2026-12-04 9:00 UTC);
    let storage = open_storage(&backend).await.unwrap();
    let store = open_store(&backend).await.unwrap();
    let scope = storage
        .scope_by_name(DEFAULT_SCOPE_NAME)
        .await
        .unwrap()
        .unwrap()
        .id;
    let of = |kind, hash: &'static str| {
        let storage = storage.clone();
        async move { storage.scope_of_key(kind, hash).await.unwrap() }
    };

    // A token's key comes with it and goes when it is revoked.
    let token = TokenId::new();
    store
        .insert_token(token, "ci", "hash-ci", now)
        .await
        .unwrap();
    assert_eq!(of(ScopeKeyKind::Token, "hash-ci").await, Some(scope));
    store.revoke_token(token, now).await.unwrap();
    assert_eq!(of(ScopeKeyKind::Token, "hash-ci").await, None);

    // A device enrollment's secret and user code; the token it mints.
    let enrollment = EnrollmentId::new();
    store
        .insert_enrollment(&NewEnrollment {
            id: enrollment,
            kind: EnrollmentKind::Device,
            purpose: axle::domain::EnrollmentPurpose::Agent,
            secret_hash: "hash-device",
            user_code_hash: Some("hash-code"),
            label: "laptop",
            host: "laptop",
            requester_ip: None,
            now,
            expires_at: now + Duration::minutes(10),
        })
        .await
        .unwrap();
    assert_eq!(
        of(ScopeKeyKind::EnrollSecret, "hash-device").await,
        Some(scope)
    );
    assert_eq!(
        of(ScopeKeyKind::EnrollUserCode, "hash-code").await,
        Some(scope)
    );
    store
        .decide_device(enrollment, true, None, now)
        .await
        .unwrap()
        .expect("approved");
    let minted = TokenId::new();
    let polled = store
        .poll_device(
            "hash-device",
            now,
            Duration::ZERO,
            &NewToken {
                id: minted,
                hash: "hash-minted",
                purpose: axle::domain::EnrollmentPurpose::Agent,
            },
        )
        .await
        .unwrap();
    assert!(matches!(polled, PollOutcome::Consumed(_)), "{polled:?}");
    assert_eq!(of(ScopeKeyKind::Token, "hash-minted").await, Some(scope));
    assert_eq!(
        store
            .token_scopes(minted)
            .await
            .unwrap()
            .iter()
            .map(|s| s.id)
            .collect::<Vec<_>>(),
        vec![scope]
    );

    // An expired enrollment's keys go when it is swept (a day after it expired).
    let later = now + Duration::days(2);
    store
        .insert_enrollment(&NewEnrollment {
            id: EnrollmentId::new(),
            kind: EnrollmentKind::Code,
            purpose: axle::domain::EnrollmentPurpose::Agent,
            secret_hash: "hash-later",
            user_code_hash: None,
            label: "x",
            host: "x",
            requester_ip: None,
            now: later,
            expires_at: later + Duration::minutes(10),
        })
        .await
        .unwrap();
    assert_eq!(of(ScopeKeyKind::EnrollSecret, "hash-device").await, None);
    assert_eq!(of(ScopeKeyKind::EnrollUserCode, "hash-code").await, None);
    assert_eq!(
        of(ScopeKeyKind::EnrollSecret, "hash-later").await,
        Some(scope)
    );

    // A hook's id: put, rotated (the old id resolves to nothing), deleted.
    let project = store
        .upsert_project("github.com/acme/hooked", "hooked", now)
        .await
        .unwrap();
    let hook = |id: &str| DeliveryHook {
        project_id: project.id,
        hook_id: id.to_string(),
        secret_sealed: vec![1, 2, 3],
        secret_fingerprint: "abcd1234".into(),
        created_at: now,
        rotated_at: None,
    };
    store.put_hook(&hook("hook-one")).await.unwrap();
    assert_eq!(of(ScopeKeyKind::Hook, "hook-one").await, Some(scope));
    store.put_hook(&hook("hook-two")).await.unwrap();
    assert_eq!(of(ScopeKeyKind::Hook, "hook-one").await, None);
    assert_eq!(of(ScopeKeyKind::Hook, "hook-two").await, Some(scope));
    assert!(store.delete_hook(project.id).await.unwrap());
    assert_eq!(of(ScopeKeyKind::Hook, "hook-two").await, None);
});

store_matrix_raw!(
    token_grants_follow_tokens,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let now = datetime!(2026-12-04 9:00 UTC);
        let default: ScopeId = uuid::Uuid::parse_str(&default_scope(&raw).await)
            .unwrap()
            .into();
        let token = TokenId::new();
        store
            .insert_token(token, "ci", "hash-ci", now)
            .await
            .unwrap();
        let names = |scopes: Vec<axle::domain::ScopeInfo>| {
            scopes.into_iter().map(|s| s.name).collect::<Vec<_>>()
        };
        assert_eq!(names(store.token_scopes(token).await.unwrap()), ["default"]);
        assert_eq!(store.list_tokens().await.unwrap().len(), 1);

        // A second scope (written directly: a database serves one today).
        let second = ScopeId::new();
        raw.execute(&format!(
            "INSERT INTO scopes (id, name, state, created_at)
             VALUES ('{second}', 'second', 'active', '2026-12-04T09:00:00.000000Z')"
        ))
        .await;
        assert!(store.grant_token_scope(token, second, now).await.unwrap());
        assert!(!store.grant_token_scope(token, second, now).await.unwrap());
        assert_eq!(
            names(store.token_scopes(token).await.unwrap()),
            ["default", "second"]
        );

        // Unknown token or scope.
        assert!(matches!(
            store.grant_token_scope(TokenId::new(), second, now).await,
            Err(StoreError::NotFound("token"))
        ));
        assert!(matches!(
            store.grant_token_scope(token, ScopeId::new(), now).await,
            Err(StoreError::NotFound("scope"))
        ));

        // A disabled scope is not offered.
        raw.execute("UPDATE scopes SET state = 'disabled' WHERE name = 'second'")
            .await;
        assert_eq!(names(store.token_scopes(token).await.unwrap()), ["default"]);
        raw.execute("UPDATE scopes SET state = 'active' WHERE name = 'second'")
            .await;

        // Taking a scope; the last one is refused.
        assert!(store.revoke_token_scope(token, default).await.unwrap());
        assert!(!store.revoke_token_scope(token, default).await.unwrap());
        assert_eq!(names(store.token_scopes(token).await.unwrap()), ["second"]);
        // Listed per scope: this handle's scope no longer grants it.
        assert!(store.list_tokens().await.unwrap().is_empty());
        assert!(matches!(
            store.revoke_token_scope(token, second).await,
            Err(StoreError::LastGrant)
        ));
        assert_eq!(names(store.token_scopes(token).await.unwrap()), ["second"]);
        assert!(store.grant_token_scope(token, default, now).await.unwrap());
        assert_eq!(store.list_tokens().await.unwrap().len(), 1);
    }
);

store_matrix_raw!(
    listed_token_scopes_batch_token_scopes,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let now = datetime!(2026-12-05 9:00 UTC);
        let names = |scopes: &[axle::domain::ScopeInfo]| {
            scopes.iter().map(|s| s.name.clone()).collect::<Vec<_>>()
        };
        let [only_default, both, only_second, revoked] = [
            TokenId::new(),
            TokenId::new(),
            TokenId::new(),
            TokenId::new(),
        ];
        for (i, t) in [only_default, both, only_second, revoked]
            .iter()
            .enumerate()
        {
            store
                .insert_token(*t, "t", &format!("hash-{i}"), now)
                .await
                .unwrap();
        }
        assert_eq!(store.listed_token_scopes().await.unwrap().len(), 4);

        // A second scope (written directly: a database serves one today).
        let second = ScopeId::new();
        raw.execute(&format!(
            "INSERT INTO scopes (id, name, state, created_at)
             VALUES ('{second}', 'second', 'active', '2026-12-05T09:00:00.000000Z')"
        ))
        .await;
        let default: ScopeId = uuid::Uuid::parse_str(&default_scope(&raw).await)
            .unwrap()
            .into();
        store.grant_token_scope(both, second, now).await.unwrap();
        store
            .grant_token_scope(only_second, second, now)
            .await
            .unwrap();
        store
            .revoke_token_scope(only_second, default)
            .await
            .unwrap();
        store.grant_token_scope(revoked, second, now).await.unwrap();
        store.revoke_token(revoked, now).await.unwrap();

        // Unrevoked tokens granted this handle's scope, each with what `token_scopes` says.
        let batch = store.listed_token_scopes().await.unwrap();
        let keys: std::collections::HashSet<_> = batch.keys().copied().collect();
        assert_eq!(keys, [only_default, both].into());
        for t in [only_default, both] {
            assert_eq!(batch[&t], store.token_scopes(t).await.unwrap());
        }
        assert_eq!(names(&batch[&both]), ["default", "second"]);
        assert_eq!(names(&batch[&only_default]), ["default"]);

        // A disabled scope is omitted, as from `token_scopes`.
        raw.execute("UPDATE scopes SET state = 'disabled' WHERE name = 'second'")
            .await;
        let batch = store.listed_token_scopes().await.unwrap();
        assert_eq!(names(&batch[&both]), ["default"]);
        assert_eq!(batch[&both], store.token_scopes(both).await.unwrap());
    }
);

pg_scope_matrix!(
    listed_token_scopes_per_handle,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let now = datetime!(2026-12-05 9:00 UTC);
        let names = |scopes: &[axle::domain::ScopeInfo]| {
            scopes.iter().map(|s| s.name.clone()).collect::<Vec<_>>()
        };
        let b_id = b.token_scopes(common::token(&*b).await).await.unwrap()[0].id;
        let in_a = TokenId::new();
        let shared = TokenId::new();
        a.insert_token(in_a, "a", "hash-a", now).await.unwrap();
        a.insert_token(shared, "shared", "hash-shared", now)
            .await
            .unwrap();
        a.grant_token_scope(shared, b_id, now).await.unwrap();

        // Each handle lists the tokens its scope grants, with all their active scopes.
        let from_a = a.listed_token_scopes().await.unwrap();
        assert!(from_a.contains_key(&in_a));
        assert_eq!(names(&from_a[&shared]), ["b", "default"]);
        let from_b = b.listed_token_scopes().await.unwrap();
        assert!(!from_b.contains_key(&in_a), "{from_b:?}");
        assert_eq!(from_b[&shared], from_a[&shared]);
        for (store, map) in [(&a, &from_a), (&b, &from_b)] {
            for (t, scopes) in map {
                assert_eq!(*scopes, store.token_scopes(*t).await.unwrap());
            }
        }
    }
);

store_matrix_raw!(
    every_table_scoped_or_listed,
    |_store: Arc<dyn Store>, raw: common::RawDb| async move {
        let tables = if raw.is_sqlite() {
            raw.texts("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
                .await
        } else {
            raw.texts(
                "SELECT table_name::text FROM information_schema.tables
                  WHERE table_schema = current_schema() ORDER BY 1",
            )
            .await
        };
        let mut scoped = 0;
        for t in &tables {
            if UNSCOPED.contains(&t.as_str()) {
                continue;
            }
            scoped += 1;
            if raw.is_sqlite() {
                let column = raw
                    .count(&format!(
                        "SELECT COUNT(*) FROM pragma_table_info('{t}')
                          WHERE name = 'scope_id' AND \"notnull\" = 1"
                    ))
                    .await;
                assert_eq!(column, 1, "{t} has no scope_id NOT NULL");
                let triggers = raw
                    .count(&format!(
                        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger'
                          AND tbl_name = '{t}'
                          AND name IN ('{t}_scope_required', '{t}_scope_fixed')"
                    ))
                    .await;
                assert_eq!(triggers, 2, "{t} lacks its scope triggers");
            } else {
                let column = raw
                    .count(&format!(
                        "SELECT COUNT(*) FROM information_schema.columns
                          WHERE table_schema = current_schema() AND table_name = '{t}'
                            AND column_name = 'scope_id' AND is_nullable = 'NO'
                            AND data_type = 'uuid'
                            AND column_default LIKE '%axl_current_scope()%'"
                    ))
                    .await;
                assert_eq!(column, 1, "{t} has no scope_id defaulting to the scope");
            }
        }
        assert_eq!(scoped, 100, "{tables:?}");
    }
);

/// The tables whose natural keys now lead with `scope_id`, and the leading column every
/// unique index on them may have instead: a scoped row's own UUID.
const PER_SCOPE_KEYS: [(&str, &[&str]); 12] = [
    ("projects", &["id"]),
    ("agents", &["id"]),
    ("task_prs", &["task_id"]),
    ("usage_records", &["id"]),
    ("settings", &[]),
    ("github_cache", &[]),
    ("github_health", &[]),
    ("server_settings", &[]),
    ("account_limits", &[]),
    ("untracked_prs", &[]),
    ("needs_you_hides", &[]),
    ("host_aliases", &[]),
];

store_matrix_raw!(
    keys_are_per_scope,
    |_store: Arc<dyn Store>, raw: common::RawDb| async move {
        for (table, uuid_led) in PER_SCOPE_KEYS {
            let leading = if raw.is_sqlite() {
                raw.texts(&format!(
                    "SELECT (SELECT name FROM pragma_index_info(l.name) WHERE seqno = 0)
                       FROM pragma_index_list('{table}') l WHERE l.\"unique\" = 1"
                ))
                .await
            } else {
                raw.texts(&format!(
                    "SELECT a.attname::text FROM pg_index x
                       JOIN pg_class t ON t.oid = x.indrelid
                       JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = x.indkey[0]
                      WHERE x.indisunique AND t.relname = '{table}'
                        AND t.relnamespace = current_schema()::regnamespace"
                ))
                .await
            };
            assert!(
                leading.iter().any(|c| c == "scope_id"),
                "{table}: no unique key leads with scope_id ({leading:?})"
            );
            for col in &leading {
                assert!(
                    col == "scope_id" || uuid_led.contains(&col.as_str()),
                    "{table}: a unique key leads with {col} ({leading:?})"
                );
            }
        }
    }
);

/// SQLite has no session settings: an insert that does not bind its scope is aborted by the
/// table's trigger, on a table rebuilt by the scope migration and on one that gained the
/// column.
#[tokio::test]
async fn sqlite_insert_without_scope_aborts() {
    let (_store, file) = common::sqlite_store().await;
    let raw = common::RawDb::sqlite(&file).await;
    for sql in [
        "INSERT INTO github_cache (key, etag, fetched_at)
         VALUES ('GET /x', 'W/1', '2026-12-04T09:00:00.000000Z')",
        "INSERT INTO outbox (kind, payload, created_at)
         VALUES ('TaskChanged', '{}', '2026-12-04T09:00:00.000000Z')",
        "INSERT INTO delivery_merge_hunks (repo, number, path, start_line, end_line)
         VALUES ('o/r', 1, 'a.rs', 1, 1)",
        "INSERT INTO projects (id, key, display_name, created_at)
         VALUES ('01900000-0000-7000-8000-000000000001', 'k', 'k',
                 '2026-12-04T09:00:00.000000Z')",
    ] {
        let err = raw.execute_raw(sql).await.expect_err(sql);
        assert!(err.to_string().contains("scope_id is required"), "{err}");
    }
    // Through the helper, the same rows go in.
    raw.execute(
        "INSERT INTO github_cache (key, etag, fetched_at)
         VALUES ('GET /x', 'W/1', '2026-12-04T09:00:00.000000Z')",
    )
    .await;
    raw.close().await;
}

#[tokio::test]
async fn sqlite_scope_id_never_changes() {
    let (store, file) = common::sqlite_store().await;
    let raw = common::RawDb::sqlite(&file).await;
    store
        .upsert_project("github.com/acme/one", "one", datetime!(2026-12-04 9:00 UTC))
        .await
        .unwrap();
    raw.execute(
        "INSERT INTO github_cache (key, etag, fetched_at)
         VALUES ('GET /x', 'W/1', '2026-12-04T09:00:00.000000Z')",
    )
    .await;
    for table in ["projects", "github_cache"] {
        let err = raw
            .execute_raw(&format!("UPDATE {table} SET scope_id = 'elsewhere'"))
            .await
            .expect_err(table);
        assert!(err.to_string().contains("scope_id never changes"), "{err}");
    }
    // Writing the same scope is not a change.
    raw.execute_raw("UPDATE projects SET scope_id = scope_id")
        .await
        .unwrap();
    raw.close().await;
}

backend_matrix!(
    default_scope_cannot_be_disabled,
    |backend: Backend| async move {
        let now = datetime!(2026-12-05 9:00 UTC);
        let storage = open_storage(&backend).await.unwrap();
        let default = storage
            .scope_by_name(DEFAULT_SCOPE_NAME)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            storage.disable_scope(default.id, now).await,
            Err(StoreError::DefaultScope)
        ));
        assert!(matches!(
            storage.disable_scope(ScopeId::new(), now).await,
            Err(StoreError::NotFound("scope"))
        ));
        let after = storage.scope_by_name(DEFAULT_SCOPE_NAME).await.unwrap();
        assert_eq!(after, Some(default.clone()), "nothing changed");
        assert!(storage.scope(default.id).await.unwrap().is_some());
    }
);

backend_matrix!(purge_refuses_active_scope, |backend: Backend| async move {
    let now = datetime!(2026-12-05 9:00 UTC);
    let storage = open_storage(&backend).await.unwrap();
    let default = storage
        .scope_by_name(DEFAULT_SCOPE_NAME)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        storage.purge_scope(default.id, 100, now).await,
        Err(StoreError::ScopeActive)
    ));
    assert_eq!(
        storage.purge_scope(ScopeId::new(), 100, now).await.unwrap(),
        axle::store::PurgeProgress {
            deleted: 0,
            done: true
        }
    );
    storage.enable_scope(default.id).await.unwrap();
    assert!(matches!(
        storage.enable_scope(ScopeId::new()).await,
        Err(StoreError::NotFound("scope"))
    ));
    assert!(storage.disabled_scope(default.id).await.unwrap().is_none());
    assert!(storage.scope(default.id).await.unwrap().is_some());
});
