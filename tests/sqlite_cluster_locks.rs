//! Cluster locks on one SQLite file from two stores, as the `web` and `worker` processes of
//! `axl serve --role all` open it: a lock one holds makes the other wait until the guard
//! drops; another key or kind is free; in memory the guard holds nothing.

use std::sync::Arc;
use std::time::Duration;

use axle::store::sqlite::SqliteStore;
use axle::store::{ClusterLock, Store};

fn temp_db() -> String {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).unwrap();
    let suffix: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let dir = std::env::temp_dir().join(format!("axl-sqlite-locks-{suffix}"));
    std::fs::create_dir_all(&dir).unwrap();
    format!("sqlite://{}", dir.join("axl.db").display())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cluster_locks_exclude_across_stores_on_one_file_and_release_on_drop() {
    let url = temp_db();
    let a: Arc<dyn Store> = Arc::new(SqliteStore::connect(&url).await.unwrap());
    let b: Arc<dyn Store> = Arc::new(SqliteStore::connect(&url).await.unwrap());
    let (p, q) = ("project-p".to_string(), "project-q".to_string());

    let held = a
        .cluster_lock(ClusterLock::WakeRouting, &[p.clone(), q.clone()])
        .await
        .unwrap();
    assert!(held.is_shared());
    // Another kind with the same key, and another key, are free.
    let merge = tokio::time::timeout(
        Duration::from_secs(5),
        b.cluster_lock(ClusterLock::UiMerge, std::slice::from_ref(&p)),
    )
    .await
    .expect("another kind is free")
    .unwrap();
    drop(merge);
    let other = tokio::time::timeout(
        Duration::from_secs(5),
        b.cluster_lock(ClusterLock::WakeRouting, &["project-r".to_string()]),
    )
    .await
    .expect("another key is free")
    .unwrap();
    drop(other);

    // Keys in the other order wait for the same locks, and get them once dropped.
    let b2 = b.clone();
    let waiter =
        tokio::spawn(async move { b2.cluster_lock(ClusterLock::WakeRouting, &[q, p]).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiter.is_finished(), "the other store waits");
    drop(held);
    let got = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("released when the guard dropped")
        .unwrap()
        .unwrap();
    assert!(got.is_shared());
}

#[tokio::test]
async fn an_in_memory_database_locks_in_its_process_only() {
    let store = SqliteStore::connect("sqlite::memory:").await.unwrap();
    let guard = store
        .cluster_lock(ClusterLock::WakeRouting, &["p".to_string()])
        .await
        .unwrap();
    assert!(!guard.is_shared());
}

/// A lock directory that cannot be made is an error, never a lock held in this process
/// only (two processes would then both proceed).
#[tokio::test]
async fn an_unusable_lock_directory_fails_closed() {
    let url = temp_db();
    let store = SqliteStore::connect(&url).await.unwrap();
    let db = url.strip_prefix("sqlite://").unwrap();
    // A plain file where the directory should be: create_dir_all fails, even for root.
    std::fs::write(format!("{db}.locks"), b"not a directory").unwrap();
    let got = store
        .cluster_lock(ClusterLock::UiMerge, &["task".to_string()])
        .await;
    assert!(
        matches!(got, Err(axle::store::StoreError::LockFailed(_))),
        "{got:?}"
    );
}

/// However many keys lock, the directory keeps at most `BUCKETS` files per kind.
#[tokio::test]
async fn lock_files_stay_bounded() {
    let url = temp_db();
    let store = SqliteStore::connect(&url).await.unwrap();
    for n in 0..2000 {
        drop(
            store
                .cluster_lock(ClusterLock::UiMerge, &[format!("task-{n}")])
                .await
                .unwrap(),
        );
    }
    let dir = format!("{}.locks", url.strip_prefix("sqlite://").unwrap());
    let files = std::fs::read_dir(dir).unwrap().count() as u64;
    assert!(files <= 256, "{files} lock files (256 buckets per kind)");
}
