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

pg_scope_matrix!(
    scope_isolation_forge_repos,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        use axle::domain::ProjectSource;
        use axle::store::{ForgeRepoSeen, ForgeRepoSync};
        let w = World::new(a, b).await;
        let repos = [ForgeRepoSeen {
            key: PROJECT.into(),
            display_name: "web".into(),
            repo_id: 1,
            full_name: "acme/web".into(),
            archived: false,
        }];
        let sync = |repos| ForgeRepoSync {
            forge: "github",
            host: "github.com",
            account_external_id: "7",
            repos,
            complete: true,
            run_started: T0,
            now: T0,
        };
        // A links its own project; the same installation bound in B creates B's own.
        assert_eq!(w.a.sync_forge_repos(sync(&repos)).await.unwrap().linked, 1);
        assert_eq!(w.b.sync_forge_repos(sync(&repos)).await.unwrap().created, 1);
        let theirs = w.a.get_project(w.project()).await.unwrap().unwrap();
        let mine = w.b.get_project_by_key(PROJECT).await.unwrap().unwrap();
        assert_ne!(mine.id, theirs.id);

        // B's empty complete listing marks only B's link gone; B cannot hide A's project.
        let later = sync(&[]);
        let later = ForgeRepoSync {
            run_started: T0 + time::Duration::minutes(1),
            now: T0 + time::Duration::minutes(1),
            ..later
        };
        assert_eq!(w.b.sync_forge_repos(later).await.unwrap().gone, 1);
        assert!(w.b.set_project_hidden(theirs.id, true, T0).await.is_err());
        let theirs = w.a.get_project(theirs.id).await.unwrap().unwrap();
        assert_eq!(theirs.app_visible, Some(true));
        assert_eq!(theirs.hidden_at, None);
        assert_eq!(
            theirs.source,
            ProjectSource::GithubApp {
                account: "7".into()
            }
        );
        let mine = w.b.get_project(mine.id).await.unwrap().unwrap();
        assert_eq!(mine.app_visible, Some(false));
    }
);
