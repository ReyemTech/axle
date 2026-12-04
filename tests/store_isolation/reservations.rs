use super::*;
use axle::store::PathsDeclaration;

pg_scope_matrix!(
    scope_isolation_reservations,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let paths = vec!["src/store/**".to_string()];
        let declare = PathsDeclaration {
            task: w.task.id,
            session: w.me.session.id,
            actor: actor(&w.me),
            paths: &paths,
            now: T0,
            token: Some(w.token),
        };
        w.a.declare_paths(&declare)
            .await
            .unwrap()
            .expect("declared in A");
        let live = w.a.live_reservations(None, T0).await.unwrap();
        assert_eq!(live.len(), 1);
        assert!(w.b.live_reservations(None, T0).await.unwrap().is_empty());
        let other = vec!["docs/**".to_string()];
        let from_b =
            w.b.declare_paths(&PathsDeclaration {
                paths: &other,
                ..declare
            })
            .await
            .unwrap();
        assert!(from_b.is_none());
        assert_eq!(w.a.live_reservations(None, T0).await.unwrap(), live);
    }
);
