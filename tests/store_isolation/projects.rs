use super::*;

pg_scope_matrix!(
    scope_isolation_projects,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let project = w.a.get_project(w.project()).await.unwrap().unwrap();
        assert!(w.b.get_project(project.id).await.unwrap().is_none());
        assert!(w.b.get_project_by_key(PROJECT).await.unwrap().is_none());
        assert!(w.b.list_projects().await.unwrap().is_empty());
        w.a.local_project(HOST, "/src/isolated", "local/isolated", "isolated", T0)
            .await
            .unwrap();
        assert!(
            w.b.find_local_project(HOST, "/src/isolated")
                .await
                .unwrap()
                .is_none()
        );

        // Renaming or adopting A's project from B applies nothing.
        let _ = w.b.rename_project(project.id, "taken").await;
        let _ = w.b.adopt_project(project.id, "taken", T0).await;

        // The same key in B is B's own project.
        let mine = w.b.upsert_project(PROJECT, "b's", T0).await.unwrap();
        assert_ne!(mine.id, project.id);
        assert_eq!(w.b.list_projects().await.unwrap(), vec![mine]);
        assert_eq!(w.a.get_project(project.id).await.unwrap().unwrap(), project);
        assert_eq!(
            w.a.get_project_by_key(PROJECT).await.unwrap().unwrap(),
            project
        );
    }
);
