//! `Store::write_pr_snapshot_merge`: a merge is recorded in the same transaction as its
//! snapshot's compare-and-swap, so only the winning write records one, and a write that
//! failed or lost leaves the retry to record it.

use crate::common;

use std::sync::Arc;

use axle::delivery::followups::revert_marks;
use axle::store::{DeliveryMergeWrite, PrKey, SnapshotWrite, Store};
use common::pausing_store::PausingStore;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::macros::datetime;

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);
const REPO: &str = "reyemtech/axle";

fn key(number: i64) -> PrKey {
    PrKey {
        forge: "github".into(),
        host: "github.com".into(),
        repo_path: REPO.into(),
        number,
    }
}

fn write<'a>(k: &'a PrKey, head: &'a str, json: &'a Value) -> SnapshotWrite<'a> {
    SnapshotWrite {
        key: k,
        head_sha: head,
        base_sha: "base",
        state: "merged",
        draft: false,
        ci: "passing",
        merge_state: "clean",
        patch_hash: None,
        snapshot: json,
        credential: "env:AXL_GITHUB_TOKEN",
        taken_at: T0,
    }
}

/// Writes `head` as PR `k`'s merged snapshot (at `revision`, `None`: an insert) with its
/// merge record (titled `head`, touching `files`).
async fn write_merge(
    store: &dyn Store,
    k: &PrKey,
    head: &str,
    revision: Option<i64>,
    files: &[String],
) -> axle::store::StoreResult<bool> {
    let revert = revert_marks(head, None, REPO);
    let json = json!({ "head": head });
    store
        .write_pr_snapshot_merge(
            &write(k, head, &json),
            revision,
            Some(&DeliveryMergeWrite {
                repo: REPO,
                number: k.number,
                title: head,
                merge_sha: Some("m1"),
                merged_at: T0,
                merged_by: None,
                is_release: false,
                revert: &revert,
                body_read: false,
                files,
                hunks: None,
                base_hunks: None,
                observed_at: Some(T0),
                additions: None,
                deletions: None,
                opened_at: None,
            }),
        )
        .await
}

store_matrix!(racing_writers_leave_the_winners_merge_only, |store: Arc<
    dyn Store,
>| async move {
    let k = key(7);
    let seed = json!({ "head": "open" });
    assert!(
        store
            .insert_pr_snapshot(&write(&k, "open", &seed))
            .await
            .unwrap()
    );
    let (fa, fb) = (vec!["src/a.rs".to_string()], vec!["src/b.rs".to_string()]);
    let (a, b) = tokio::join!(
        write_merge(&*store, &k, "pa", Some(0), &fa),
        write_merge(&*store, &k, "pb", Some(0), &fb),
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert!(a ^ b, "exactly one write wins: {a} {b}");
    let (winner, files) = if a { ("pa", &fa) } else { ("pb", &fb) };
    let row = store.pr_snapshot(&k).await.unwrap().unwrap();
    assert_eq!((row.head_sha.as_str(), row.revision), (winner, 1));
    let merge = store
        .delivery_merge(REPO, 7)
        .await
        .unwrap()
        .expect("recorded");
    assert_eq!(merge.title, winner, "the winner's record, not the loser's");
    assert_eq!(&merge.files, files);

    // A first read that finds a row already there writes nothing and records nothing.
    let k8 = key(8);
    let other = json!({ "head": "x" });
    assert!(
        store
            .insert_pr_snapshot(&write(&k8, "x", &other))
            .await
            .unwrap()
    );
    assert!(!write_merge(&*store, &k8, "late", None, &fa).await.unwrap());
    assert!(store.delivery_merge(REPO, 8).await.unwrap().is_none());
    // Nothing stored yet: the insert writes and records.
    assert!(
        write_merge(&*store, &key(9), "first", None, &fa)
            .await
            .unwrap()
    );
    assert_eq!(
        store.delivery_merge(REPO, 9).await.unwrap().unwrap().title,
        "first"
    );
});

store_matrix!(
    a_failed_or_lost_write_leaves_the_retry_to_record,
    |store: Arc<dyn Store>| async move {
        let paused = PausingStore::new(store);
        let store: &dyn Store = &*paused;
        let k = key(7);
        let seed = json!({ "head": "open" });
        assert!(
            store
                .insert_pr_snapshot(&write(&k, "open", &seed))
                .await
                .unwrap()
        );
        let files = vec!["src/a.rs".to_string()];
        // The first attempt fails: neither the snapshot nor the merge is stored.
        paused.fail_once("write_pr_snapshot_merge");
        assert!(write_merge(store, &k, "m", Some(0), &files).await.is_err());
        assert_eq!(store.pr_snapshot(&k).await.unwrap().unwrap().revision, 0);
        assert!(store.delivery_merge(REPO, 7).await.unwrap().is_none());
        // One at a stale revision loses and records nothing.
        assert!(!write_merge(store, &k, "m", Some(5), &files).await.unwrap());
        assert!(store.delivery_merge(REPO, 7).await.unwrap().is_none());
        // The retry at the stored revision records it.
        assert!(write_merge(store, &k, "m", Some(0), &files).await.unwrap());
        let merge = store
            .delivery_merge(REPO, 7)
            .await
            .unwrap()
            .expect("recorded");
        assert_eq!((merge.title.as_str(), merge.files.clone()), ("m", files));
        assert_eq!(store.pr_snapshot(&k).await.unwrap().unwrap().revision, 1);
    }
);
