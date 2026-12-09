//! Forge credentials and accounts in the store: one current credential per slot, replaced
//! and revoked in one transaction with the sealed value wiped, a listing without secrets,
//! and installation bindings that keep their first binding across refreshes.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::store::{
    AccountBinding, AccountStatus, CredentialPurpose, ForgeAccount, ForgeAccountWrite,
    ForgeCredentialInfo, ForgeCredentialKind, ForgeCredentialStatus, NewForgeCredential,
    RepoSelection, Store,
};
use serde_json::json;
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);

fn pat<'a>(
    purpose: CredentialPurpose,
    sealed: &'a str,
    last4: &'a str,
    now: OffsetDateTime,
) -> NewForgeCredential<'a> {
    NewForgeCredential {
        forge: "github",
        host: "github.com",
        kind: ForgeCredentialKind::Pat,
        purpose,
        sealed,
        key_id: "k1",
        last4: Some(last4),
        account_login: Some("mario"),
        permissions: None,
        expires_at: Some(T0 + Duration::days(30)),
        created_by: "owner",
        now,
    }
}

async fn put(store: &Arc<dyn Store>, c: &NewForgeCredential<'_>) -> ForgeCredentialInfo {
    store.put_forge_credential(c).await.expect("put")
}

store_matrix!(
    put_credential_round_trips,
    |store: Arc<dyn Store>| async move {
        let info = put(
            &store,
            &pat(CredentialPurpose::Read, "U0VBTEVE", "abcd", T0),
        )
        .await;
        assert_eq!(info.forge, "github");
        assert_eq!(info.host, "github.com");
        assert_eq!(info.kind, ForgeCredentialKind::Pat);
        assert_eq!(info.purpose, CredentialPurpose::Read);
        assert_eq!(info.key_id, "k1");
        assert_eq!(info.last4.as_deref(), Some("abcd"));
        assert_eq!(info.account_login.as_deref(), Some("mario"));
        assert_eq!(info.expires_at, Some(T0 + Duration::days(30)));
        assert_eq!(info.last_used_at, None);
        assert_eq!(info.status, ForgeCredentialStatus::Active);
        assert_eq!(info.status_reason, None);
        assert_eq!(info.created_by, "owner");
        assert_eq!(info.created_at, T0);
        assert_eq!(info.updated_at, T0);

        let sealed = store
            .forge_credential_sealed(
                "github",
                "github.com",
                ForgeCredentialKind::Pat,
                CredentialPurpose::Read,
            )
            .await
            .unwrap()
            .expect("current row");
        assert_eq!(sealed.info, info);
        assert_eq!(sealed.sealed, "U0VBTEVE");
        let shown = format!("{sealed:?}");
        assert!(!shown.contains("U0VBTEVE"), "{shown}");

        // Another host is another slot.
        assert!(
            store
                .forge_credential_sealed(
                    "github",
                    "ghe.acme.io",
                    ForgeCredentialKind::Pat,
                    CredentialPurpose::Read,
                )
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(store.list_forge_credentials().await.unwrap(), vec![info]);
    }
);

store_matrix!(
    put_credential_replaces_current,
    |store: Arc<dyn Store>| async move {
        let first = put(
            &store,
            &pat(CredentialPurpose::Read, "Zmlyc3Q=", "aaaa", T0),
        )
        .await;
        let second = put(
            &store,
            &pat(
                CredentialPurpose::Read,
                "c2Vjb25k",
                "bbbb",
                T0 + Duration::minutes(1),
            ),
        )
        .await;
        assert_ne!(first.id, second.id);
        let listed = store.list_forge_credentials().await.unwrap();
        assert_eq!(listed, vec![second.clone()]);
        let sealed = store
            .forge_credential_sealed(
                "github",
                "github.com",
                ForgeCredentialKind::Pat,
                CredentialPurpose::Read,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sealed.info.id, second.id);
        assert_eq!(sealed.sealed, "c2Vjb25k");
        // The replaced row is history: its status cannot change any more.
        assert!(
            !store
                .set_forge_credential_status(first.id, ForgeCredentialStatus::Active, None, T0)
                .await
                .unwrap()
        );
    }
);

store_matrix!(purposes_are_separate, |store: Arc<dyn Store>| async move {
    let merge = put(
        &store,
        &pat(CredentialPurpose::Merge, "bWVyZ2U=", "mmmm", T0),
    )
    .await;
    let read = put(
        &store,
        &pat(CredentialPurpose::Read, "cmVhZA==", "rrrr", T0),
    )
    .await;
    let listed = store.list_forge_credentials().await.unwrap();
    // By purpose word: merge before read.
    assert_eq!(listed, vec![merge, read]);
});

store_matrix!(invalid_stays_current, |store: Arc<dyn Store>| async move {
    let info = put(
        &store,
        &pat(CredentialPurpose::Read, "cmVhZA==", "rrrr", T0),
    )
    .await;
    let later = T0 + Duration::minutes(3);
    assert!(
        store
            .set_forge_credential_status(
                info.id,
                ForgeCredentialStatus::Invalid,
                Some("GitHub answered 401"),
                later,
            )
            .await
            .unwrap()
    );
    let sealed = store
        .forge_credential_sealed(
            "github",
            "github.com",
            ForgeCredentialKind::Pat,
            CredentialPurpose::Read,
        )
        .await
        .unwrap()
        .expect("an invalid row stays current");
    assert_eq!(sealed.info.status, ForgeCredentialStatus::Invalid);
    assert_eq!(
        sealed.info.status_reason.as_deref(),
        Some("GitHub answered 401")
    );
    assert_eq!(sealed.info.updated_at, later);
    assert_eq!(sealed.sealed, "cmVhZA==");
    assert_eq!(store.list_forge_credentials().await.unwrap().len(), 1);
});

store_matrix!(revoked_is_final, |store: Arc<dyn Store>| async move {
    let info = put(
        &store,
        &pat(CredentialPurpose::Read, "cmVhZA==", "rrrr", T0),
    )
    .await;
    assert!(
        store
            .set_forge_credential_status(info.id, ForgeCredentialStatus::Revoked, None, T0)
            .await
            .unwrap()
    );
    assert!(
        store
            .forge_credential_sealed(
                "github",
                "github.com",
                ForgeCredentialKind::Pat,
                CredentialPurpose::Read,
            )
            .await
            .unwrap()
            .is_none()
    );
    assert!(store.list_forge_credentials().await.unwrap().is_empty());
    for status in [
        ForgeCredentialStatus::Active,
        ForgeCredentialStatus::Invalid,
        ForgeCredentialStatus::Revoked,
    ] {
        assert!(
            !store
                .set_forge_credential_status(info.id, status, None, T0)
                .await
                .unwrap()
        );
    }
    // An unknown id changes nothing.
    assert!(
        !store
            .set_forge_credential_status(
                uuid::Uuid::now_v7(),
                ForgeCredentialStatus::Invalid,
                None,
                T0
            )
            .await
            .unwrap()
    );
    // The slot is free again.
    put(&store, &pat(CredentialPurpose::Read, "bmV3", "nnnn", T0)).await;
});

store_matrix!(touch_sets_last_used, |store: Arc<dyn Store>| async move {
    let info = put(
        &store,
        &pat(CredentialPurpose::Read, "cmVhZA==", "rrrr", T0),
    )
    .await;
    let at = T0 + Duration::minutes(5);
    store.touch_forge_credential(info.id, at).await.unwrap();
    let listed = store.list_forge_credentials().await.unwrap();
    assert_eq!(listed[0].last_used_at, Some(at));
    // Touching is not a change of the credential.
    assert_eq!(listed[0].updated_at, T0);
});

store_matrix!(
    app_row_requires_purpose_any,
    |store: Arc<dyn Store>| async move {
        let mut app = pat(CredentialPurpose::Read, "YXBw", "", T0);
        app.kind = ForgeCredentialKind::App;
        app.last4 = None;
        assert!(store.put_forge_credential(&app).await.is_err());
        let mut wrong = pat(CredentialPurpose::Any, "cGF0", "pppp", T0);
        wrong.kind = ForgeCredentialKind::Pat;
        assert!(store.put_forge_credential(&wrong).await.is_err());
        app.purpose = CredentialPurpose::Any;
        let info = put(&store, &app).await;
        assert_eq!(info.kind, ForgeCredentialKind::App);
        assert_eq!(info.purpose, CredentialPurpose::Any);
        assert_eq!(store.list_forge_credentials().await.unwrap(), vec![info]);
    }
);

store_matrix_raw!(
    revoke_wipes_the_sealed_value,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let first = put(
            &store,
            &pat(CredentialPurpose::Read, "Zmlyc3Q=", "aaaa", T0),
        )
        .await;
        let second = put(
            &store,
            &pat(CredentialPurpose::Read, "c2Vjb25k", "bbbb", T0),
        )
        .await;
        store
            .set_forge_credential_status(second.id, ForgeCredentialStatus::Revoked, None, T0)
            .await
            .unwrap();
        let sealed = raw
            .texts(
                "SELECT sealed FROM forge_credentials WHERE status = 'revoked' ORDER BY created_at",
            )
            .await;
        assert_eq!(sealed, vec![String::new(), String::new()]);
        let revoked = raw
            .count("SELECT COUNT(*) FROM forge_credentials WHERE status = 'revoked'")
            .await;
        assert_eq!(revoked, 2);
        // Their metadata stays as history.
        let ids = raw
            .texts("SELECT CAST(id AS TEXT) FROM forge_credentials ORDER BY id")
            .await;
        let mut want = vec![first.id.to_string(), second.id.to_string()];
        want.sort();
        assert_eq!(ids, want);
    }
);

// ---------------------------------------------------------------- accounts

async fn upsert(
    store: &Arc<dyn Store>,
    host: &str,
    external_id: &str,
    repositories: &[String],
    binding: AccountBinding,
    now: OffsetDateTime,
) -> ForgeAccount {
    let permissions = json!({"pull_requests": "write", "contents": "read"});
    let events = vec!["pull_request".to_string(), "check_run".to_string()];
    store
        .upsert_forge_account(&ForgeAccountWrite {
            forge: "github",
            host,
            external_id,
            account_login: "acme",
            account_kind: "organization",
            app_id: "123",
            selection: RepoSelection::Selected,
            repositories,
            permissions: &permissions,
            events: &events,
            status: AccountStatus::Active,
            binding,
            now,
        })
        .await
        .expect("upsert")
}

store_matrix!(
    upsert_account_round_trips,
    |store: Arc<dyn Store>| async move {
        let repos = vec!["acme/web".to_string(), "acme/api".to_string()];
        let a = upsert(&store, "github.com", "7", &repos, AccountBinding::State, T0).await;
        assert_eq!(a.forge, "github");
        assert_eq!(a.host, "github.com");
        assert_eq!(a.external_id, "7");
        assert_eq!(a.account_login, "acme");
        assert_eq!(a.account_kind, "organization");
        assert_eq!(a.app_id, "123");
        assert_eq!(a.selection, RepoSelection::Selected);
        assert_eq!(a.repositories, repos);
        assert_eq!(
            a.permissions,
            json!({"pull_requests": "write", "contents": "read"})
        );
        assert_eq!(a.events, vec!["pull_request", "check_run"]);
        assert_eq!(a.status, AccountStatus::Active);
        assert_eq!(a.binding, AccountBinding::State);
        assert_eq!(a.bound_at, T0);
        assert_eq!(a.refreshed_at, T0);
        assert_eq!(a.created_at, T0);
        assert_eq!(a.updated_at, T0);
        assert_eq!(
            store
                .list_forge_accounts("github", "github.com")
                .await
                .unwrap(),
            vec![a]
        );
    }
);

store_matrix!(
    upsert_keeps_first_binding,
    |store: Arc<dyn Store>| async move {
        let first = upsert(
            &store,
            "github.com",
            "7",
            &["acme/web".to_string()],
            AccountBinding::State,
            T0,
        )
        .await;
        let t1 = T0 + Duration::hours(1);
        let api = vec!["acme/api".to_string()];
        let again = upsert(&store, "github.com", "7", &api, AccountBinding::Auto, t1).await;
        assert_eq!(again.id, first.id);
        assert_eq!(again.binding, AccountBinding::State);
        assert_eq!(again.bound_at, T0);
        assert_eq!(again.created_at, T0);
        assert_eq!(again.refreshed_at, t1);
        assert_eq!(again.updated_at, t1);
        assert_eq!(again.repositories, api);
        assert_eq!(
            store
                .list_forge_accounts("github", "github.com")
                .await
                .unwrap()
                .len(),
            1
        );
    }
);

store_matrix!(list_accounts_by_host, |store: Arc<dyn Store>| async move {
    let none: Vec<String> = Vec::new();
    let b = upsert(&store, "github.com", "8", &none, AccountBinding::Auto, T0).await;
    let a = upsert(&store, "github.com", "10", &none, AccountBinding::Auto, T0).await;
    upsert(&store, "ghe.acme.io", "7", &none, AccountBinding::Auto, T0).await;
    // By external id (text order).
    assert_eq!(
        store
            .list_forge_accounts("github", "github.com")
            .await
            .unwrap(),
        vec![a, b]
    );
    assert!(
        store
            .list_forge_accounts("gitlab", "github.com")
            .await
            .unwrap()
            .is_empty()
    );
});

store_matrix!(set_account_status, |store: Arc<dyn Store>| async move {
    let none: Vec<String> = Vec::new();
    upsert(&store, "github.com", "7", &none, AccountBinding::Auto, T0).await;
    let t1 = T0 + Duration::minutes(2);
    assert!(
        store
            .set_forge_account_status("github", "github.com", "7", AccountStatus::Suspended, t1)
            .await
            .unwrap()
    );
    let got = store
        .list_forge_accounts("github", "github.com")
        .await
        .unwrap();
    assert_eq!(got[0].status, AccountStatus::Suspended);
    assert_eq!(got[0].updated_at, t1);
    assert!(
        !store
            .set_forge_account_status("github", "github.com", "99", AccountStatus::Removed, t1)
            .await
            .unwrap()
    );
    // A refresh reports the forge's current status again.
    let back = upsert(&store, "github.com", "7", &none, AccountBinding::Auto, t1).await;
    assert_eq!(back.status, AccountStatus::Active);
});
