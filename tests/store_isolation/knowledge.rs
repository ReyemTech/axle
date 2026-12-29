use super::*;
use axle::domain::FindingId;
use axle::store::{
    FindingAction, FindingEmbeddingWrite, FindingFilter, FindingKind, FindingStatusChange,
    NewProjectFinding,
};

pg_scope_matrix!(
    scope_isolation_findings,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let paths = vec!["src/a.rs".to_string()];
        let post = NewProjectFinding {
            id: FindingId::new(),
            project: w.project(),
            kind: FindingKind::Fact,
            title: "a note",
            body: "",
            evidence: None,
            paths: &paths,
            symbol: Some("run"),
            task: Some(w.task.id),
            tags: &[],
            author: Some(w.me.agent.id),
            now: T0,
            guard_since: None,
        };
        let f = w.a.post_finding(&post).await.unwrap().finding;
        let filter = FindingFilter {
            project: w.project(),
            kind: None,
            status: None,
            include_closed: true,
            task: None,
            tags: &[],
            paths: &[],
            query: None,
            no_docs: false,
            fold_key: None,
            limit: 10,
        };
        let in_a = w.a.get_finding(f.id).await.unwrap();
        // B reads none of A's notes and changes none.
        assert!(w.b.get_finding(f.id).await.unwrap().is_none());
        assert!(w.b.list_findings(&filter).await.unwrap().is_empty());
        assert!(
            w.b.list_findings_needing_embedding("m", 10)
                .await
                .unwrap()
                .is_empty()
        );
        let step = FindingStatusChange {
            id: f.id,
            action: FindingAction::Archive,
            reason: None,
            agent: None,
            now: T0,
        };
        assert!(!w.b.set_finding_status(&step).await.unwrap());
        let write = FindingEmbeddingWrite {
            id: f.id,
            model: "m",
            vector: &[1.0],
            title: &f.title,
            body: &f.body,
        };
        assert!(!w.b.set_finding_embedding(&write).await.unwrap());
        assert_eq!(w.a.get_finding(f.id).await.unwrap(), in_a);
    }
);
