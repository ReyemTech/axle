#[macro_use]
mod common;

use axle::config::Backend;
use axle::domain::{EnrollmentId, EnrollmentKind, ScopeId, ScopeState, TokenId};
use axle::store::{
    DEFAULT_SCOPE_NAME, Isolation, NewEnrollment, ScopeKeyKind, StoreError, open_storage,
    open_store,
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

        // A second scope is refused.
        assert!(matches!(
            storage.create_scope("second", now).await,
            Err(StoreError::SingleScope)
        ));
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
