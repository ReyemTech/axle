//! The leader heartbeat: one unscoped row for the whole database, replaced by each write.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::store::{LeaderHeartbeat, Store};
use time::macros::datetime;

store_matrix!(
    leader_heartbeat_starts_empty_and_keeps_the_last_write,
    |store: Arc<dyn Store>| async move {
        assert_eq!(store.leader_heartbeat().await.unwrap(), None);

        let first = datetime!(2026-12-14 4:00:00.250 UTC);
        store
            .write_leader_heartbeat("replica-a", first)
            .await
            .unwrap();
        assert_eq!(
            store.leader_heartbeat().await.unwrap(),
            Some(LeaderHeartbeat {
                holder: "replica-a".into(),
                beat_at: first,
            })
        );

        // The next beat, by the same holder or a new one, replaces the row.
        let second = datetime!(2026-12-14 4:00:10.5 UTC);
        store
            .write_leader_heartbeat("replica-b", second)
            .await
            .unwrap();
        assert_eq!(
            store.leader_heartbeat().await.unwrap(),
            Some(LeaderHeartbeat {
                holder: "replica-b".into(),
                beat_at: second,
            })
        );
    }
);

// One heartbeat for the database: a handle bound to another scope reads the same row.
pg_scope_matrix!(leader_heartbeat_is_shared_across_scopes, |a: Arc<
    dyn Store,
>,
                                                            b: Arc<
    dyn Store,
>| async move {
    let at = datetime!(2026-12-14 4:00 UTC);
    a.write_leader_heartbeat("replica-a", at).await.unwrap();
    assert_eq!(
        b.leader_heartbeat().await.unwrap(),
        Some(LeaderHeartbeat {
            holder: "replica-a".into(),
            beat_at: at,
        })
    );
});
