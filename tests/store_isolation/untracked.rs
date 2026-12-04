use super::*;
use axle::store::UntrackedSeen;

pg_scope_matrix!(
    scope_isolation_untracked,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let seen = UntrackedSeen {
            project_id: w.project(),
            repo: "acme/isolated".into(),
            number: 7,
            url: "https://github.com/acme/isolated/pull/7".into(),
            title: "untracked".into(),
            author: "someone".into(),
            is_bot: false,
            head_ref: "feature".into(),
            base_ref: "main".into(),
            head_sha: "abc".into(),
            trouble: vec![],
            now: T0,
        };
        w.a.upsert_untracked_pr(&seen).await.unwrap();
        let listed = w.a.untracked_prs(w.project()).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert!(w.b.untracked_prs(w.project()).await.unwrap().is_empty());
        assert!(
            !w.b.dismiss_untracked_pr("acme/isolated", 7, T0)
                .await
                .unwrap()
        );
        assert_eq!(w.a.untracked_prs(w.project()).await.unwrap(), listed);
    }
);
