use super::*;
use axle::settings::SettingScope;

pg_scope_matrix!(
    scope_isolation_settings,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let value = serde_json::json!(3);
        assert!(
            w.a.put_setting(
                SettingScope::User,
                "work.max_parallel_builds",
                Some(&value),
                "a",
                T0
            )
            .await
            .unwrap()
        );
        let before = w.a.server_settings().await.unwrap();
        assert!(
            w.b.list_settings(SettingScope::User)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(w.b.all_settings().await.unwrap().is_empty());
        assert!(
            w.b.setting_events(SettingScope::User, 10)
                .await
                .unwrap()
                .is_empty()
        );
        let project = SettingScope::Project(w.project());
        assert!(w.b.list_settings(project).await.unwrap().is_empty());

        // The same key in B is B's own.
        let other = serde_json::json!(1);
        assert!(
            w.b.put_setting(
                SettingScope::User,
                "work.max_parallel_builds",
                Some(&other),
                "b",
                T0
            )
            .await
            .unwrap()
        );
        let in_a = w.a.list_settings(SettingScope::User).await.unwrap();
        assert_eq!(in_a.len(), 1);
        assert_eq!(in_a[0].value, value);
        assert_eq!(
            w.b.list_settings(SettingScope::User).await.unwrap()[0].value,
            other
        );

        // Server settings are per scope too.
        let b_server = w.b.server_settings().await.unwrap();
        w.b.put_server_settings(&b_server, T0 + Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(w.a.server_settings().await.unwrap(), before);
    }
);
