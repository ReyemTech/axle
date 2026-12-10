use super::*;
use axle::store::{
    AccountBinding, AccountStatus, CredentialPurpose, ForgeAccountWrite, ForgeCredentialKind,
    ForgeCredentialStatus, NewForgeCredential, RepoSelection,
};

pg_scope_matrix!(
    scope_isolation_forge_credentials,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let new = |sealed: &'static str| NewForgeCredential {
            forge: "github",
            host: "github.com",
            kind: ForgeCredentialKind::Pat,
            purpose: CredentialPurpose::Read,
            sealed,
            key_id: "k1",
            last4: Some("abcd"),
            account_login: None,
            permissions: None,
            expires_at: None,
            created_by: "owner",
            now: T0,
        };
        let mine = a.put_forge_credential(&new("YQ==")).await.unwrap();

        // B sees nothing of A's, and cannot change it.
        assert!(b.list_forge_credentials().await.unwrap().is_empty());
        assert!(
            b.forge_credential_sealed(
                "github",
                "github.com",
                ForgeCredentialKind::Pat,
                CredentialPurpose::Read
            )
            .await
            .unwrap()
            .is_none()
        );
        assert!(
            !b.set_forge_credential_status(mine.id, ForgeCredentialStatus::Revoked, None, T0)
                .await
                .unwrap()
        );
        b.touch_forge_credential(mine.id, T0 + Duration::minutes(1))
            .await
            .unwrap();

        // B's own credential in the same slot does not replace A's.
        let theirs = b.put_forge_credential(&new("Yg==")).await.unwrap();
        assert_ne!(theirs.id, mine.id);
        let still = a
            .forge_credential_sealed(
                "github",
                "github.com",
                ForgeCredentialKind::Pat,
                CredentialPurpose::Read,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(still.info.id, mine.id);
        assert_eq!(still.info.status, ForgeCredentialStatus::Active);
        assert_eq!(still.info.last_used_at, None);
        assert_eq!(still.sealed, "YQ==");
    }
);

pg_scope_matrix!(
    scope_isolation_forge_accounts,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let repos = vec!["acme/web".to_string()];
        let permissions = serde_json::json!({});
        let write = |login: &'static str| ForgeAccountWrite {
            forge: "github",
            host: "github.com",
            external_id: "7",
            account_login: login,
            account_kind: "organization",
            app_id: "123",
            selection: RepoSelection::Selected,
            repositories: &repos,
            permissions: &permissions,
            events: &[],
            status: AccountStatus::Active,
            binding: AccountBinding::State,
            now: T0,
        };
        let mine = a.upsert_forge_account(&write("a")).await.unwrap();

        // B lists nothing of A's and cannot change its status.
        assert!(
            b.list_forge_accounts("github", "github.com")
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            !b.set_forge_account_status("github", "github.com", "7", AccountStatus::Removed, T0)
                .await
                .unwrap()
        );

        // The same installation bound in B is B's own row; A's is untouched.
        let theirs = b.upsert_forge_account(&write("b")).await.unwrap();
        assert_ne!(theirs.id, mine.id);
        let still = a.list_forge_accounts("github", "github.com").await.unwrap();
        assert_eq!(still, vec![mine]);
    }
);
