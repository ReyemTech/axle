use super::*;

pg_scope_matrix!(
    scope_isolation_auth,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let later = T0 + Duration::minutes(5);
        let tokens = w.a.list_tokens().await.unwrap();
        assert!(w.b.list_tokens().await.unwrap().is_empty());
        assert!(
            w.b.list_pending_enrollments(later)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(w.b.token_scopes(w.token).await.is_ok());
        // A's token is not used, revoked or listed from B.
        assert_eq!(
            w.b.check_token(&w.token_hash, time::OffsetDateTime::now_utc())
                .await
                .unwrap(),
            None
        );
        assert!(matches!(
            w.b.revoke_token(w.token, later).await,
            Err(axle::store::StoreError::NotFound("token"))
        ));
        // A's enrollment is not cancelled or redeemed from B.
        assert!(!w.b.cancel_enrollment(w.enrollment, later).await.unwrap());
        let minted = TokenId::new();
        assert!(
            w.b.consume_code(
                "hash-enroll",
                HOST,
                later,
                &axle::store::NewToken {
                    id: minted,
                    hash: "hash-minted",
                    purpose: axle::domain::EnrollmentPurpose::Agent
                },
            )
            .await
            .unwrap()
            .is_none()
        );
        // A is unchanged: its token still works there, its enrollment is still pending.
        assert_eq!(w.a.list_tokens().await.unwrap(), tokens);
        assert_eq!(
            w.a.check_token(&w.token_hash, time::OffsetDateTime::now_utc())
                .await
                .unwrap(),
            Some(w.token)
        );
        let pending = w.a.list_pending_enrollments(later).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, w.enrollment);
    }
);
