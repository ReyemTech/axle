//! The delivery engine's work queue: enqueue dedupes on the PR key and never pulls a
//! backed-off row forward unless nudged, a claim is one guarded statement that leases a due
//! row once, an expired lease is taken over, and finish acts only under the live lease token.

use std::sync::Arc;

use axle::store::BranchSide;
use axle::store::{
    ActionMode, ActionOutcome, DecisionKind, ENGINE_PRUNE_BATCH, EngineActionFilter,
    EngineActionWrite, EngineMarkWrite, EnginePruned, EngineWork, NewEngineWork, PrKey,
    ShadowDiffFilter, ShadowDiffWrite, ShadowVerdict, SnapshotWrite, Store, StoredSnapshot,
    WorkEnd, WorkReason, WorkState,
};
use axle::store::{
    NewEngineObservation, OBSERVATION_ERROR_MAX, ObservationTally, ObserveOutcome,
    RepoSnapshotCount,
};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);
const LEASE: Duration = Duration::minutes(5);

fn key(number: i64) -> PrKey {
    PrKey {
        forge: "github".into(),
        host: "github.com".into(),
        repo_path: "reyemtech/axle".into(),
        number,
    }
}

async fn enqueue(
    store: &Arc<dyn Store>,
    key: &PrKey,
    reason: WorkReason,
    not_before: OffsetDateTime,
    now: OffsetDateTime,
) -> EngineWork {
    store
        .enqueue_engine_work(&NewEngineWork {
            key,
            reason,
            not_before,
            now,
            origin: axle::store::WorkOrigin::Reconcile,
            origin_detail: None,
        })
        .await
        .unwrap()
}

store_matrix!(enqueue_dedupes_on_key, |store: Arc<dyn Store>| async move {
    let k = key(7);
    let first = enqueue(&store, &k, WorkReason::Reconcile, T0, T0).await;
    let second = enqueue(&store, &k, WorkReason::Reconcile, T0, T0).await;
    assert_eq!(first.id, second.id);
    assert_eq!(first.state, WorkState::Queued);
    assert_eq!(first.reason, WorkReason::Reconcile);
    assert!(!first.requeue);

    let other = enqueue(&store, &key(8), WorkReason::Reconcile, T0, T0).await;
    assert_ne!(other.id, first.id);

    // One row for the key: claim the two due rows, then nothing is left.
    assert!(store.claim_engine_work(T0, LEASE).await.unwrap().is_some());
    assert!(store.claim_engine_work(T0, LEASE).await.unwrap().is_some());
    assert!(store.claim_engine_work(T0, LEASE).await.unwrap().is_none());
});

store_matrix!(claim_leases_once, |store: Arc<dyn Store>| async move {
    let k = key(7);
    let queued = enqueue(&store, &k, WorkReason::Reconcile, T0, T0).await;
    let claimed = store
        .claim_engine_work(T0, LEASE)
        .await
        .unwrap()
        .expect("a due row");
    assert_eq!(claimed.id, queued.id);
    assert_eq!(claimed.state, WorkState::Leased);
    assert_eq!(claimed.lease_until, Some(T0 + LEASE));
    assert!(claimed.lease_token.is_some());
    assert!(store.claim_engine_work(T0, LEASE).await.unwrap().is_none());
});

store_matrix!(claim_skips_not_before, |store: Arc<dyn Store>| async move {
    let later = T0 + Duration::minutes(1);
    enqueue(&store, &key(7), WorkReason::Reconcile, later, T0).await;
    assert!(store.claim_engine_work(T0, LEASE).await.unwrap().is_none());
    assert!(
        store
            .claim_engine_work(later, LEASE)
            .await
            .unwrap()
            .is_some()
    );
});

store_matrix!(
    claim_takes_over_expired_lease,
    |store: Arc<dyn Store>| async move {
        enqueue(&store, &key(7), WorkReason::Reconcile, T0, T0).await;
        let first = store.claim_engine_work(T0, LEASE).await.unwrap().unwrap();
        let later = T0 + Duration::minutes(6);
        let second = store
            .claim_engine_work(later, LEASE)
            .await
            .unwrap()
            .expect("the lease lapsed");
        assert_eq!(second.id, first.id);
        assert_ne!(second.lease_token, first.lease_token);
        assert!(
            !store
                .finish_engine_work(first.id, first.lease_token.unwrap(), WorkEnd::Done, later)
                .await
                .unwrap()
        );
        assert!(store.engine_work(&key(7)).await.unwrap().is_some());
    }
);

store_matrix!(
    enqueue_reconcile_keeps_backoff,
    |store: Arc<dyn Store>| async move {
        let k = key(7);
        enqueue(&store, &k, WorkReason::Reconcile, T0, T0).await;
        let w = store.claim_engine_work(T0, LEASE).await.unwrap().unwrap();
        let backoff = T0 + Duration::minutes(15);
        assert!(
            store
                .finish_engine_work(
                    w.id,
                    w.lease_token.unwrap(),
                    WorkEnd::Retry {
                        not_before: backoff,
                        error_class: "rate_limited",
                        error: "slow down",
                    },
                    T0,
                )
                .await
                .unwrap()
        );

        let soon = T0 + Duration::minutes(1);
        let kept = enqueue(&store, &k, WorkReason::Reconcile, soon, soon).await;
        assert_eq!(kept.not_before, backoff);
        assert_eq!(kept.reason, WorkReason::Reconcile);
        assert_eq!(
            store.engine_work(&k).await.unwrap().unwrap().not_before,
            backoff
        );

        let nudged = enqueue(&store, &k, WorkReason::Nudge, soon, soon).await;
        assert_eq!(nudged.not_before, soon);
        assert_eq!(nudged.reason, WorkReason::Nudge);
        assert_eq!(
            store.engine_work(&k).await.unwrap().unwrap().not_before,
            soon
        );
    }
);

store_matrix!(
    enqueue_while_leased_requeues,
    |store: Arc<dyn Store>| async move {
        let k = key(7);
        enqueue(&store, &k, WorkReason::Reconcile, T0, T0).await;
        let w = store.claim_engine_work(T0, LEASE).await.unwrap().unwrap();
        let nudged = enqueue(&store, &k, WorkReason::Nudge, T0, T0).await;
        assert!(nudged.requeue);
        assert_eq!(nudged.state, WorkState::Leased);

        assert!(
            store
                .finish_engine_work(w.id, w.lease_token.unwrap(), WorkEnd::Done, T0)
                .await
                .unwrap()
        );
        let again = store.engine_work(&k).await.unwrap().expect("row stays");
        assert_eq!(again.state, WorkState::Queued);
        assert!(!again.requeue);
        assert_eq!(again.attempts, 0);
        assert!(again.lease_token.is_none());

        let w = store.claim_engine_work(T0, LEASE).await.unwrap().unwrap();
        assert!(
            store
                .finish_engine_work(w.id, w.lease_token.unwrap(), WorkEnd::Done, T0)
                .await
                .unwrap()
        );
        assert!(store.engine_work(&k).await.unwrap().is_none());
    }
);

store_matrix!(
    finish_retry_records_error,
    |store: Arc<dyn Store>| async move {
        let k = key(7);
        enqueue(&store, &k, WorkReason::Reconcile, T0, T0).await;
        let w = store.claim_engine_work(T0, LEASE).await.unwrap().unwrap();
        let retry_at = T0 + Duration::minutes(2);
        assert!(
            store
                .finish_engine_work(
                    w.id,
                    w.lease_token.unwrap(),
                    WorkEnd::Retry {
                        not_before: retry_at,
                        error_class: "missing_permission",
                        error: "pull_requests=read",
                    },
                    T0,
                )
                .await
                .unwrap()
        );
        let row = store.engine_work(&k).await.unwrap().unwrap();
        assert_eq!(row.attempts, 1);
        assert_eq!(row.state, WorkState::Queued);
        assert_eq!(row.not_before, retry_at);
        assert_eq!(row.last_error_class.as_deref(), Some("missing_permission"));
        assert_eq!(row.last_error.as_deref(), Some("pull_requests=read"));
        assert!(row.lease_token.is_none() && row.lease_until.is_none());
    }
);

fn snapshot_json(head: &str) -> serde_json::Value {
    serde_json::json!({ "head": head, "labels": ["a", "b"], "n": 3 })
}

fn write<'a>(
    key: &'a PrKey,
    head: &'a str,
    snapshot: &'a serde_json::Value,
    taken_at: OffsetDateTime,
) -> SnapshotWrite<'a> {
    SnapshotWrite {
        key,
        head_sha: head,
        base_sha: "base0",
        state: "open",
        draft: true,
        ci: "pending",
        merge_state: "behind",
        patch_hash: None,
        snapshot,
        credential: "env:AXL_GITHUB_TOKEN",
        taken_at,
    }
}

store_matrix!(pr_snapshots_reads_many_keys_in_one_call, |store: Arc<
    dyn Store,
>| async move {
    let other = |n: i64| PrKey {
        repo_path: "reyemtech/other".into(),
        ..key(n)
    };
    let stored = [key(1), key(2), other(1)];
    for (i, k) in stored.iter().enumerate() {
        let head = format!("h{i}");
        let json = snapshot_json(&head);
        assert!(
            store
                .upsert_pr_snapshot(&write(k, &head, &json, T0))
                .await
                .unwrap()
        );
    }
    let mut keys = stored.to_vec();
    keys.push(other(9)); // no snapshot: omitted
    assert!(store.pr_snapshots(&[]).await.unwrap().is_empty());
    let mut got = store.pr_snapshots(&keys).await.unwrap();
    got.sort_by(|a, b| (&a.key.repo_path, a.key.number).cmp(&(&b.key.repo_path, b.key.number)));
    let mut want = Vec::new();
    for k in &stored {
        want.push(store.pr_snapshot(k).await.unwrap().expect("stored"));
    }
    want.sort_by(|a, b| (&a.key.repo_path, a.key.number).cmp(&(&b.key.repo_path, b.key.number)));
    assert_eq!(got, want);
});

store_matrix!(
    upsert_snapshot_round_trips,
    |store: Arc<dyn Store>| async move {
        let k = key(7);
        let json = snapshot_json("aaa");
        assert!(
            store
                .upsert_pr_snapshot(&write(&k, "aaa", &json, T0))
                .await
                .unwrap()
        );
        let got = store.pr_snapshot(&k).await.unwrap().expect("stored");
        assert_eq!(
            got,
            StoredSnapshot {
                key: k.clone(),
                head_sha: "aaa".into(),
                base_sha: "base0".into(),
                state: "open".into(),
                draft: true,
                ci: "pending".into(),
                merge_state: "behind".into(),
                patch_hash: None,
                snapshot: json.clone(),
                credential: "env:AXL_GITHUB_TOKEN".into(),
                taken_at: T0,
                revision: 0,
            }
        );

        // A later write replaces the row, and a patch hash is kept.
        let json2 = snapshot_json("bbb");
        let mut w = write(&k, "bbb", &json2, T0 + Duration::minutes(1));
        w.patch_hash = Some("ph1");
        w.draft = false;
        assert!(store.upsert_pr_snapshot(&w).await.unwrap());
        let got = store.pr_snapshot(&k).await.unwrap().unwrap();
        assert_eq!(got.head_sha, "bbb");
        assert_eq!(got.patch_hash.as_deref(), Some("ph1"));
        assert!(!got.draft);
        assert_eq!(got.snapshot, json2);
        assert!(store.pr_snapshot(&key(8)).await.unwrap().is_none());
    }
);

store_matrix!(
    upsert_snapshot_keeps_newer,
    |store: Arc<dyn Store>| async move {
        let k = key(7);
        let json = snapshot_json("new");
        assert!(
            store
                .upsert_pr_snapshot(&write(&k, "new", &json, T0 + Duration::minutes(2)))
                .await
                .unwrap()
        );
        let older = snapshot_json("old");
        assert!(
            !store
                .upsert_pr_snapshot(&write(&k, "old", &older, T0 + Duration::minutes(1)))
                .await
                .unwrap()
        );
        let got = store.pr_snapshot(&k).await.unwrap().unwrap();
        assert_eq!(got.head_sha, "new");
        assert_eq!(got.taken_at, T0 + Duration::minutes(2));
        // The insert starts at revision 0 and the refused older write left it there.
        assert_eq!(got.revision, 0);
        // An accepted write (same `taken_at` included) bumps it.
        let same = snapshot_json("same");
        assert!(
            store
                .upsert_pr_snapshot(&write(&k, "same", &same, T0 + Duration::minutes(2)))
                .await
                .unwrap()
        );
        let got = store.pr_snapshot(&k).await.unwrap().unwrap();
        assert_eq!((got.head_sha.as_str(), got.revision), ("same", 1));
    }
);

store_matrix!(replace_snapshot_is_a_compare_and_swap, |store: Arc<
    dyn Store,
>| async move {
    let k = key(7);
    let json = snapshot_json("aaa");
    // Nothing stored: a replace never inserts.
    assert!(
        !store
            .replace_pr_snapshot(&write(&k, "aaa", &json, T0), 0)
            .await
            .unwrap()
    );
    assert!(store.pr_snapshot(&k).await.unwrap().is_none());
    assert!(
        store
            .upsert_pr_snapshot(&write(&k, "aaa", &json, T0))
            .await
            .unwrap()
    );
    let read = store.pr_snapshot(&k).await.unwrap().unwrap();
    assert_eq!(read.revision, 0);

    // Two writers that read the same revision: exactly one wins.
    let (ja, jb) = (snapshot_json("pa"), snapshot_json("pb"));
    let (wa, wb) = (write(&k, "pa", &ja, T0), write(&k, "pb", &jb, T0));
    let (a, b) = tokio::join!(
        store.replace_pr_snapshot(&wa, read.revision),
        store.replace_pr_snapshot(&wb, read.revision),
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert!(a ^ b, "exactly one replace wins: {a} {b}");
    let got = store.pr_snapshot(&k).await.unwrap().unwrap();
    assert_eq!(got.revision, 1);
    let winner = if a { "pa" } else { "pb" };
    assert_eq!(got.head_sha, winner);
    assert_eq!(got.snapshot, snapshot_json(winner));
    assert_eq!(got.taken_at, T0);

    // A stale revision is refused and changes nothing.
    let late = snapshot_json("late");
    assert!(
        !store
            .replace_pr_snapshot(&write(&k, "late", &late, T0), 0)
            .await
            .unwrap()
    );
    let unchanged = store.pr_snapshot(&k).await.unwrap().unwrap();
    assert_eq!(unchanged, got);

    // The current revision is taken, and bumped again.
    assert!(
        store
            .replace_pr_snapshot(&write(&k, "late", &late, T0), 1)
            .await
            .unwrap()
    );
    let got = store.pr_snapshot(&k).await.unwrap().unwrap();
    assert_eq!((got.head_sha.as_str(), got.revision), ("late", 2));

    // A full read in between bumps the revision, so a patch read before it is refused.
    let full = snapshot_json("full");
    assert!(
        store
            .upsert_pr_snapshot(&write(&k, "full", &full, T0 + Duration::minutes(1)))
            .await
            .unwrap()
    );
    assert!(
        !store
            .replace_pr_snapshot(&write(&k, "patch", &late, T0), 2)
            .await
            .unwrap()
    );
    let got = store.pr_snapshot(&k).await.unwrap().unwrap();
    assert_eq!((got.head_sha.as_str(), got.revision), ("full", 3));

    // Another PR's row is untouched.
    assert!(store.pr_snapshot(&key(8)).await.unwrap().is_none());
});

store_matrix!(
    repo_snapshots_by_number,
    |store: Arc<dyn Store>| async move {
        let json = snapshot_json("x");
        let (k7, k3) = (key(7), key(3));
        let other = PrKey {
            repo_path: "reyemtech/other".into(),
            ..key(1)
        };
        for k in [&k7, &k3, &other] {
            store
                .upsert_pr_snapshot(&write(k, "x", &json, T0))
                .await
                .unwrap();
        }
        let got = store
            .repo_pr_snapshots("github", "github.com", "reyemtech/axle")
            .await
            .unwrap();
        let numbers: Vec<i64> = got.iter().map(|s| s.key.number).collect();
        assert_eq!(numbers, vec![3, 7]);
    }
);

/// A snapshot JSON whose change has head branch `source`.
fn head_json(source: &str) -> serde_json::Value {
    serde_json::json!({ "change": {
        "source_branch": source, "cross_repository": false, "target_branch": "main"
    } })
}

store_matrix!(
    open_snapshots_by_branch_finds_the_open_prs_on_a_branch,
    |store: Arc<dyn Store>| async move {
        let (b, c, other) = (
            head_json("feat/b"),
            head_json("feat/c"),
            head_json("feat/b"),
        );
        // #3 and #7 have head feat/b, #5 feat/c; #4 on feat/b is closed; #9 on feat/b is
        // in another repo.
        store
            .upsert_pr_snapshot(&write(&key(3), "x", &b, T0))
            .await
            .unwrap();
        store
            .upsert_pr_snapshot(&write(&key(7), "x", &b, T0))
            .await
            .unwrap();
        store
            .upsert_pr_snapshot(&write(&key(5), "x", &c, T0))
            .await
            .unwrap();
        let k4 = key(4);
        let mut closed = write(&k4, "x", &b, T0);
        closed.state = "closed";
        store.upsert_pr_snapshot(&closed).await.unwrap();
        let elsewhere = PrKey {
            repo_path: "reyemtech/other".into(),
            ..key(9)
        };
        store
            .upsert_pr_snapshot(&write(&elsewhere, "x", &other, T0))
            .await
            .unwrap();

        let by = |branch: &'static str, repo: &'static str| {
            let store = store.clone();
            async move {
                store
                    .open_snapshots_by_branch(
                        "github",
                        "github.com",
                        repo,
                        branch,
                        BranchSide::Head,
                    )
                    .await
                    .unwrap()
                    .iter()
                    .map(|s| s.key.number)
                    .collect::<Vec<_>>()
            }
        };
        // Several open PRs on one head: highest number first.
        assert_eq!(by("feat/b", "reyemtech/axle").await, vec![7, 3]);
        assert_eq!(by("feat/c", "reyemtech/axle").await, vec![5]);
        assert_eq!(by("feat/b", "reyemtech/other").await, vec![9]);
        assert!(by("feat/x", "reyemtech/axle").await.is_empty());
        // Another forge or host is another repo.
        assert!(
            store
                .open_snapshots_by_branch(
                    "gitlab",
                    "github.com",
                    "reyemtech/axle",
                    "feat/b",
                    BranchSide::Head,
                )
                .await
                .unwrap()
                .is_empty()
        );
        // The row comes back whole.
        let got = store
            .open_snapshots_by_branch(
                "github",
                "github.com",
                "reyemtech/axle",
                "feat/c",
                BranchSide::Head,
            )
            .await
            .unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].key, key(5));
        assert_eq!(got[0].snapshot, c);
        assert_eq!(got[0].state, "open");
        // By base: every open PR targeting main here, whatever its head.
        let base = |branch: &'static str| {
            let store = store.clone();
            async move {
                store
                    .open_snapshots_by_branch(
                        "github",
                        "github.com",
                        "reyemtech/axle",
                        branch,
                        BranchSide::Base,
                    )
                    .await
                    .unwrap()
                    .iter()
                    .map(|s| s.key.number)
                    .collect::<Vec<_>>()
            }
        };
        assert_eq!(base("main").await, vec![7, 5, 3]);
        assert!(base("feat/b").await.is_empty());

        // A complete repo read that started after T0 refreshed #3 only (taken the moment it
        // started): #7 left the open list. A PR-level read, or another repo's, proves
        // nothing.
        let repo = key(0);
        let k3 = key(3);
        store
            .upsert_pr_snapshot(&write(&k3, "x", &b, T0 + Duration::seconds(30)))
            .await
            .unwrap();
        fn read(k: &PrKey, at: OffsetDateTime) -> NewEngineObservation<'_> {
            NewEngineObservation {
                started_at: at,
                ..obs(k, at + Duration::seconds(2), None)
            }
        }
        store
            .record_engine_observation(&read(&key(7), T0 + Duration::seconds(30)))
            .await
            .unwrap();
        store
            .record_engine_observation(&read(&elsewhere_repo(), T0 + Duration::seconds(30)))
            .await
            .unwrap();
        assert_eq!(by("feat/b", "reyemtech/axle").await, vec![7, 3]);
        store
            .record_engine_observation(&read(&repo, T0 + Duration::seconds(30)))
            .await
            .unwrap();
        assert_eq!(by("feat/b", "reyemtech/axle").await, vec![3]);
        // A later failed or truncated read does not bring #7 back.
        let failed = NewEngineObservation {
            started_at: T0 + Duration::minutes(2),
            ..obs(&repo, T0 + Duration::minutes(3), Some("forge"))
        };
        store.record_engine_observation(&failed).await.unwrap();
        let truncated = NewEngineObservation {
            truncated: true,
            ..read(&repo, T0 + Duration::minutes(4))
        };
        store.record_engine_observation(&truncated).await.unwrap();
        assert_eq!(by("feat/b", "reyemtech/axle").await, vec![3]);
        // The other repo's own complete read missed its #9 as well.
        assert!(by("feat/b", "reyemtech/other").await.is_empty());

        // Once #3 merges, nothing open is left on feat/b in the repo.
        let mut merged = write(&k3, "x", &b, T0 + Duration::minutes(5));
        merged.state = "merged";
        store.upsert_pr_snapshot(&merged).await.unwrap();
        assert!(by("feat/b", "reyemtech/axle").await.is_empty());
    }
);

/// Repo-level key of reyemtech/other.
fn elsewhere_repo() -> PrKey {
    PrKey {
        repo_path: "reyemtech/other".into(),
        ..key(0)
    }
}

// By head, a fork's head branch of the same name, or a snapshot that does not say where
// its head is, is never listed; the same-repository PR is. By base, all three are.
store_matrix!(
    open_snapshots_by_branch_lists_same_repo_heads_only,
    |store: Arc<dyn Store>| async move {
        let fork = serde_json::json!({ "change": {
            "source_branch": "main", "cross_repository": true, "target_branch": "main"
        } });
        let unknown = serde_json::json!({ "change": {
            "source_branch": "main", "target_branch": "main"
        } });
        let ours = head_json("main");
        let (k1, k2, k3) = (key(1), key(2), key(3));
        for (k, json) in [(&k1, &fork), (&k2, &unknown), (&k3, &ours)] {
            store
                .upsert_pr_snapshot(&write(k, "x", json, T0))
                .await
                .unwrap();
        }
        for (side, want) in [
            (BranchSide::Head, vec![3]),
            (BranchSide::Base, vec![3, 2, 1]),
        ] {
            let got: Vec<i64> = store
                .open_snapshots_by_branch("github", "github.com", "reyemtech/axle", "main", side)
                .await
                .unwrap()
                .iter()
                .map(|s| s.key.number)
                .collect();
            assert_eq!(got, want, "{side:?}");
        }
    }
);

store_matrix!(
    prune_engine_log_by_age,
    |store: Arc<dyn Store>| async move {
        let json = snapshot_json("x");
        store
            .upsert_pr_snapshot(&write(&key(1), "x", &json, T0))
            .await
            .unwrap();
        store
            .upsert_pr_snapshot(&write(&key(2), "x", &json, T0 + Duration::days(40)))
            .await
            .unwrap();
        let pruned = store
            .prune_engine_log(T0 + Duration::days(30), ENGINE_PRUNE_BATCH)
            .await
            .unwrap();
        assert_eq!(
            pruned,
            EnginePruned {
                actions: 0,
                snapshots: 1,
                shadow_diffs: 0,
                observations: 0,
            }
        );
        assert!(store.pr_snapshot(&key(1)).await.unwrap().is_none());
        assert!(store.pr_snapshot(&key(2)).await.unwrap().is_some());
    }
);

store_matrix!(next_due_is_the_earliest_claimable, |store: Arc<
    dyn Store,
>| async move {
    assert_eq!(
        store.next_engine_work_due().await.unwrap(),
        None,
        "empty queue"
    );
    let later = T0 + Duration::minutes(10);
    let sooner = T0 + Duration::minutes(2);
    enqueue(&store, &key(1), WorkReason::Reconcile, later, T0).await;
    enqueue(&store, &key(2), WorkReason::Reconcile, sooner, T0).await;
    assert_eq!(store.next_engine_work_due().await.unwrap(), Some(sooner));

    // A leased row is claimable again when its lease runs out.
    let claimed = store
        .claim_engine_work(sooner, LEASE)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claimed.key, key(2));
    assert_eq!(
        store.next_engine_work_due().await.unwrap(),
        Some(sooner + LEASE)
    );

    // A retry queues it with its backoff: the earliest is that backoff, not the lease.
    let retry_at = sooner + Duration::minutes(1);
    assert!(
        store
            .finish_engine_work(
                claimed.id,
                claimed.lease_token.unwrap(),
                WorkEnd::Retry {
                    not_before: retry_at,
                    error_class: "transient",
                    error: "x",
                },
                sooner,
            )
            .await
            .unwrap()
    );
    assert_eq!(store.next_engine_work_due().await.unwrap(), Some(retry_at));
});

// ---------------------------------------------------------------- decisions (DE 3/8)

fn on_repo(repo: &str, number: i64) -> PrKey {
    PrKey {
        repo_path: repo.into(),
        ..key(number)
    }
}

struct Act<'a> {
    key: &'a PrKey,
    head: &'a str,
    rule: &'a str,
    task: Option<Uuid>,
    decision: DecisionKind,
    reason: &'a str,
    outcome: ActionOutcome,
    credential: Option<&'a str>,
    idem: Option<&'a str>,
}

impl<'a> Act<'a> {
    fn new(key: &'a PrKey, rule: &'a str, reason: &'a str) -> Self {
        Self {
            key,
            head: "aaa",
            rule,
            task: None,
            decision: DecisionKind::Skip,
            reason,
            outcome: ActionOutcome::Skipped,
            credential: None,
            idem: None,
        }
    }
}

async fn record(
    store: &Arc<dyn Store>,
    a: &Act<'_>,
    now: OffsetDateTime,
) -> axle::store::EngineAction {
    let detail = serde_json::json!({});
    store
        .record_engine_action(&EngineActionWrite {
            key: a.key,
            head_sha: a.head,
            rule: a.rule,
            task_id: a.task,
            decision: a.decision,
            action_kind: (a.decision == DecisionKind::Action).then_some("note_ci_failing"),
            idempotency_key: a.idem,
            reason: a.reason,
            mode: ActionMode::Shadow,
            outcome: a.outcome,
            error_class: None,
            credential: a.credential,
            detail: &detail,
            now,
            source: None,
        })
        .await
        .unwrap()
}

store_matrix!(record_engine_action_repeats_bump_count, |store: Arc<
    dyn Store,
>| async move {
    let k = key(7);
    let a = Act::new(&k, "ci_note", "CI is passing on head aaa");
    let first = record(&store, &a, T0).await;
    assert_eq!(first.seen_count, 1);
    assert_eq!(first.finished_at, Some(T0));
    let again = record(&store, &a, T0 + Duration::minutes(1)).await;
    assert_eq!(again.id, first.id);
    assert_eq!(again.seen_count, 2);
    assert_eq!(again.first_seen_at, T0);
    assert_eq!(again.last_seen_at, T0 + Duration::minutes(1));

    let changed = Act::new(&k, "ci_note", "CI is failing on head aaa");
    let other = record(&store, &changed, T0 + Duration::minutes(2)).await;
    assert_ne!(other.id, first.id);
    assert_eq!(other.seen_count, 1);
    // Back to the first decision: a new row, since the newest row differs.
    let back = record(&store, &a, T0 + Duration::minutes(3)).await;
    assert_ne!(back.id, first.id);
    let all = store
        .list_engine_actions(&EngineActionFilter::default())
        .await
        .unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(all[0].id, back.id, "newest last_seen_at first");
});

store_matrix!(engine_action_pending_has_no_finish, |store: Arc<
    dyn Store,
>| async move {
    let k = key(7);
    let mut a = Act::new(&k, "ci_note", "would note");
    a.decision = DecisionKind::Action;
    a.outcome = ActionOutcome::Pending;
    let row = record(&store, &a, T0).await;
    assert_eq!(row.finished_at, None);
    assert_eq!(row.decision, DecisionKind::Action);
    assert_eq!(row.action_kind.as_deref(), Some("note_ci_failing"));
    assert_eq!(row.mode, ActionMode::Shadow);
});

store_matrix!(engine_action_filters, |store: Arc<dyn Store>| async move {
    let web = on_repo("acme/web", 1);
    let api = on_repo("acme/api", 2);
    let task = Uuid::now_v7();
    let mut a = Act::new(&web, "ci_note", "r1");
    a.task = Some(task);
    a.credential = Some("env:AXL_GITHUB_MERGE_TOKEN");
    record(&store, &a, T0).await;
    let mut b = Act::new(&api, "review_round", "r2");
    b.decision = DecisionKind::Action;
    b.outcome = ActionOutcome::Pending;
    b.head = "bbb";
    record(&store, &b, T0).await;
    let list = |f: EngineActionFilter| {
        let store = store.clone();
        async move { store.list_engine_actions(&f).await.unwrap() }
    };
    let only = |rows: Vec<axle::store::EngineAction>| {
        rows.into_iter()
            .map(|r| r.key.repo_path)
            .collect::<Vec<_>>()
    };
    let web_only = vec!["acme/web".to_string()];
    let api_only = vec!["acme/api".to_string()];
    assert_eq!(
        only(
            list(EngineActionFilter {
                repo_path: Some("acme/web".into()),
                ..Default::default()
            })
            .await
        ),
        web_only
    );
    assert_eq!(
        only(
            list(EngineActionFilter {
                number: Some(2),
                ..Default::default()
            })
            .await
        ),
        api_only
    );
    assert_eq!(
        only(
            list(EngineActionFilter {
                head_sha: Some("bbb".into()),
                ..Default::default()
            })
            .await
        ),
        api_only
    );
    assert_eq!(
        only(
            list(EngineActionFilter {
                rule: Some("ci_note".into()),
                ..Default::default()
            })
            .await
        ),
        web_only
    );
    assert_eq!(
        only(
            list(EngineActionFilter {
                outcome: Some(ActionOutcome::Pending),
                ..Default::default()
            })
            .await
        ),
        api_only
    );
    assert_eq!(
        only(
            list(EngineActionFilter {
                credential: Some("env:AXL_GITHUB_MERGE_TOKEN".into()),
                ..Default::default()
            })
            .await
        ),
        web_only
    );
    assert_eq!(
        only(
            list(EngineActionFilter {
                task_id: Some(task),
                ..Default::default()
            })
            .await
        ),
        web_only
    );
    assert_eq!(
        list(EngineActionFilter {
            limit: 1,
            ..Default::default()
        })
        .await
        .len(),
        1
    );
});

store_matrix!(latest_engine_actions_for_task_one_per_rule, |store: Arc<
    dyn Store,
>| async move {
    let k = key(7);
    let task = Uuid::now_v7();
    let mut old = Act::new(&k, "ci_note", "old");
    old.task = Some(task);
    record(&store, &old, T0).await;
    let mut new = Act::new(&k, "ci_note", "new");
    new.task = Some(task);
    record(&store, &new, T0 + Duration::minutes(1)).await;
    let mut rr = Act::new(&k, "review_round", "rr");
    rr.task = Some(task);
    record(&store, &rr, T0).await;
    let mut other = Act::new(&k, "ci_note", "other task");
    other.task = Some(Uuid::now_v7());
    record(&store, &other, T0 + Duration::minutes(5)).await;

    let rows = store.latest_engine_actions_for_task(task).await.unwrap();
    let got: Vec<(&str, &str)> = rows
        .iter()
        .map(|r| (r.rule.as_str(), r.reason.as_str()))
        .collect();
    assert_eq!(got, [("ci_note", "new"), ("review_round", "rr")]);
});

store_matrix!(latest_engine_actions_of_rule_newest_per_pr, |store: Arc<
    dyn Store,
>| async move {
    let (a, b, c) = (key(7), on_repo("acme/api", 7), key(8));
    record(&store, &Act::new(&a, "auto_merge", "old"), T0).await;
    record(
        &store,
        &Act::new(&a, "auto_merge", "new"),
        T0 + Duration::minutes(2),
    )
    .await;
    // Another rule, newer, on the same PR is not this rule's.
    record(
        &store,
        &Act::new(&a, "ci_note", "ci"),
        T0 + Duration::minutes(5),
    )
    .await;
    // The same number in another repository is another PR.
    record(&store, &Act::new(&b, "auto_merge", "api"), T0).await;
    // A PR not asked for is left out.
    record(&store, &Act::new(&c, "auto_merge", "unasked"), T0).await;

    assert!(
        store
            .latest_engine_actions_of_rule("auto_merge", &[])
            .await
            .unwrap()
            .is_empty()
    );
    let rows = store
        .latest_engine_actions_of_rule("auto_merge", &[a.clone(), b.clone(), key(9)])
        .await
        .unwrap();
    let mut got: Vec<(String, i64, &str)> = rows
        .iter()
        .map(|r| (r.key.repo_path.clone(), r.key.number, r.reason.as_str()))
        .collect();
    got.sort();
    assert_eq!(
        got,
        [
            ("acme/api".to_string(), 7, "api"),
            (a.repo_path.clone(), 7, "new"),
        ]
    );
});

store_matrix!(
    latest_engine_actions_for_task_keeps_each_repo,
    |store: Arc<dyn Store>| async move {
        // Two PRs with the same number in different repositories are two entries.
        let k1 = key(7);
        let k2 = PrKey {
            repo_path: "reyemtech/other".into(),
            ..key(7)
        };
        let task = Uuid::now_v7();
        let mut a = Act::new(&k1, "ci_note", "axle");
        a.task = Some(task);
        record(&store, &a, T0).await;
        let mut b = Act::new(&k2, "ci_note", "other");
        b.task = Some(task);
        record(&store, &b, T0 + Duration::minutes(1)).await;
        let rows = store.latest_engine_actions_for_task(task).await.unwrap();
        let got: Vec<(&str, &str)> = rows
            .iter()
            .map(|r| (r.key.repo_path.as_str(), r.reason.as_str()))
            .collect();
        assert_eq!(
            got,
            [("reyemtech/axle", "axle"), ("reyemtech/other", "other")]
        );
    }
);

store_matrix!(
    record_engine_action_new_task_gets_its_own_row,
    |store: Arc<dyn Store>| async move {
        // The PR moves from task A to task B with the same head and decision: B gets a row of
        // its own, and A keeps its history.
        let k = key(7);
        let (task_a, task_b) = (Uuid::now_v7(), Uuid::now_v7());
        let mut a = Act::new(&k, "ci_note", "CI is passing on head aaa");
        a.task = Some(task_a);
        let row_a = record(&store, &a, T0).await;
        let mut b = Act::new(&k, "ci_note", "CI is passing on head aaa");
        b.task = Some(task_b);
        let row_b = record(&store, &b, T0 + Duration::minutes(1)).await;
        assert_ne!(row_b.id, row_a.id);
        assert_eq!(row_b.task_id, Some(task_b));
        assert_eq!(row_b.seen_count, 1);
        let again = record(&store, &b, T0 + Duration::minutes(2)).await;
        assert_eq!(again.id, row_b.id, "a repeat under B bumps B's row");
        assert_eq!(again.seen_count, 2);
        // Linked to both tasks at once, each task coalesces on its own row: no row per pass.
        let back = record(&store, &a, T0 + Duration::minutes(3)).await;
        assert_eq!(back.id, row_a.id, "a repeat under A bumps A's row");
        assert_eq!(back.seen_count, 2);

        let all = store
            .list_engine_actions(&EngineActionFilter::default())
            .await
            .unwrap();
        assert_eq!(all.len(), 2);
        let latest_b = store.latest_engine_actions_for_task(task_b).await.unwrap();
        assert_eq!(latest_b.len(), 1);
        assert_eq!(latest_b[0].id, row_b.id);
        let latest_a = store.latest_engine_actions_for_task(task_a).await.unwrap();
        assert_eq!(latest_a.len(), 1);
        assert_eq!(latest_a[0].id, row_a.id);
        assert_eq!(latest_a[0].seen_count, 2);
        assert_eq!(latest_a[0].task_id, Some(task_a));
    }
);

store_matrix!(
    engine_action_done_by_key,
    |store: Arc<dyn Store>| async move {
        let k = key(7);
        let mut a = Act::new(&k, "ci_note", "would note");
        a.decision = DecisionKind::Action;
        a.outcome = ActionOutcome::Pending;
        a.idem = Some("ci_note:acme/web#7@aaa");
        record(&store, &a, T0).await;
        assert!(
            !store
                .engine_action_done("ci_note:acme/web#7@aaa")
                .await
                .unwrap()
        );
        a.outcome = ActionOutcome::Done;
        record(&store, &a, T0).await;
        assert!(
            store
                .engine_action_done("ci_note:acme/web#7@aaa")
                .await
                .unwrap()
        );
        assert!(!store.engine_action_done("other").await.unwrap());
    }
);

store_matrix!(
    engine_marks_put_once_and_list,
    |store: Arc<dyn Store>| async move {
        let k = key(7);
        let d1 = serde_json::json!({"requested_head": "aaa"});
        let d2 = serde_json::json!({"other": 1});
        let mark = |head: &'static str, detail: &'static serde_json::Value, at| EngineMarkWrite {
            key: &k,
            head_sha: head,
            rule: "review_round",
            detail,
            now: at,
        };
        let d1: &'static serde_json::Value = Box::leak(Box::new(d1));
        let d2: &'static serde_json::Value = Box::leak(Box::new(d2));
        assert!(store.put_engine_mark(&mark("aaa", d1, T0)).await.unwrap());
        assert!(
            !store.put_engine_mark(&mark("aaa", d2, T0)).await.unwrap(),
            "kept"
        );
        assert!(
            store
                .put_engine_mark(&mark("bbb", d2, T0 + Duration::minutes(1)))
                .await
                .unwrap()
        );
        let marks = store.engine_marks(&k).await.unwrap();
        assert_eq!(marks.len(), 2);
        assert_eq!(marks[0].head_sha, "aaa");
        assert_eq!(marks[0].detail, *d1);
        assert!(store.engine_marks(&key(8)).await.unwrap().is_empty());
    }
);

store_matrix!(engine_marks_merge_only_the_members_set, |store: Arc<
    dyn Store,
>| async move {
    let k = key(7);
    let mark = |detail, at| EngineMarkWrite {
        key: &k,
        head_sha: "any",
        rule: "auto_merge",
        detail,
        now: at,
    };
    // No mark yet: the members become the mark (null members are left out).
    let dequeue = serde_json::json!({"dequeued_head": "aaa", "dequeued_at": "t1", "x": null});
    store.merge_engine_mark(&mark(&dequeue, T0)).await.unwrap();
    let marks = store.engine_marks(&k).await.unwrap();
    assert_eq!(marks.len(), 1);
    assert_eq!(
        marks[0].detail,
        serde_json::json!({"dequeued_head": "aaa", "dequeued_at": "t1"})
    );
    // A resume written in between (the whole detail, as a reader saw it, then changed):
    // a later merge of the dequeue's members keeps its `paused: false`, not a stale copy.
    let resumed = serde_json::json!({"paused": false, "at": "t2", "dequeued_head": "aaa", "dequeued_at": "t1"});
    assert!(store.update_engine_mark(&mark(&resumed, T0)).await.unwrap());
    let later = T0 + Duration::minutes(5);
    let again = serde_json::json!({"dequeued_head": "bbb", "dequeued_at": "t3"});
    store.merge_engine_mark(&mark(&again, later)).await.unwrap();
    // And a pause's members keep the dequeue just recorded.
    let pause = serde_json::json!({"paused": true, "at": "t4"});
    store.merge_engine_mark(&mark(&pause, later)).await.unwrap();
    let marks = store.engine_marks(&k).await.unwrap();
    assert_eq!(marks.len(), 1);
    assert_eq!(
        marks[0].detail,
        serde_json::json!({"paused": true, "at": "t4", "dequeued_head": "bbb", "dequeued_at": "t3"})
    );
    assert_eq!(marks[0].created_at, T0, "the mark keeps its creation time");
    // A non-object detail is replaced by the members.
    let k9 = key(9);
    let scalar = serde_json::json!("old");
    store
        .put_engine_mark(&EngineMarkWrite {
            key: &k9,
            ..mark(&scalar, T0)
        })
        .await
        .unwrap();
    store
        .merge_engine_mark(&EngineMarkWrite {
            key: &k9,
            ..mark(&pause, T0)
        })
        .await
        .unwrap();
    assert_eq!(
        store.engine_marks(&k9).await.unwrap()[0].detail,
        serde_json::json!({"paused": true, "at": "t4"})
    );
    // Another PR's marks are untouched.
    assert!(store.engine_marks(&key(8)).await.unwrap().is_empty());
});

store_matrix!(engine_marks_update_their_detail_in_place, |store: Arc<
    dyn Store,
>| async move {
    let k = key(7);
    let d1 = serde_json::json!({"failing": ["test"]});
    let d2 = serde_json::json!({"failing": ["test", "lint"]});
    let mark = |head, detail, at| EngineMarkWrite {
        key: &k,
        head_sha: head,
        rule: "ci_note",
        detail,
        now: at,
    };
    // No mark yet: nothing to update.
    assert!(
        !store
            .update_engine_mark(&mark("aaa", &d2, T0))
            .await
            .unwrap()
    );
    assert!(store.put_engine_mark(&mark("aaa", &d1, T0)).await.unwrap());
    let later = T0 + Duration::minutes(5);
    assert!(
        store
            .update_engine_mark(&mark("aaa", &d2, later))
            .await
            .unwrap()
    );
    // The same detail again changes nothing.
    assert!(
        !store
            .update_engine_mark(&mark("aaa", &d2, later))
            .await
            .unwrap()
    );
    let marks = store.engine_marks(&k).await.unwrap();
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].detail, d2);
    assert_eq!(marks[0].created_at, T0, "the mark keeps its creation time");
    // Another PR's mark at the same head is untouched.
    assert!(store.engine_marks(&key(8)).await.unwrap().is_empty());
});

fn diff<'a>(
    k: &'a PrKey,
    verdict: ShadowVerdict,
    engine: &'a str,
    now: OffsetDateTime,
) -> ShadowDiffWrite<'a> {
    ShadowDiffWrite {
        key: k,
        head_sha: "aaa",
        rule: "ci_note",
        task_id: None,
        verdict,
        engine_decision: DecisionKind::Action,
        engine_reason: engine,
        old_reason: "no note",
        engine_kind: None,
        old_kind: None,
        engine_action_id: None,
        now,
    }
}

store_matrix!(shadow_diff_lists_when_the_engine_decided, |store: Arc<
    dyn Store,
>| async move {
    // The diff names the engine's decision row; the list reads that row's first sighting
    // as `decided_at`, however often the comparison was written again since.
    let k = key(7);
    let act = record(
        &store,
        &Act {
            decision: DecisionKind::Action,
            outcome: ActionOutcome::Pending,
            ..Act::new(&k, "ci_note", "CI failing")
        },
        T0,
    )
    .await;
    // A later sighting of the same decision does not move it.
    record(
        &store,
        &Act {
            decision: DecisionKind::Action,
            outcome: ActionOutcome::Pending,
            ..Act::new(&k, "ci_note", "CI failing")
        },
        T0 + Duration::minutes(5),
    )
    .await;
    let mut w = diff(
        &k,
        ShadowVerdict::EngineOnly,
        "CI failing",
        T0 + Duration::minutes(15),
    );
    w.engine_action_id = Some(act.id);
    let written = store.upsert_shadow_diff(&w).await.unwrap();
    assert_eq!(written.decided_at, None, "only the list reads it");
    w.now = T0 + Duration::minutes(20);
    store.upsert_shadow_diff(&w).await.unwrap();
    let k8 = key(8);
    store
        .upsert_shadow_diff(&diff(&k8, ShadowVerdict::Match, "skip", T0))
        .await
        .unwrap();
    let rows = store
        .list_shadow_diffs(&ShadowDiffFilter::default())
        .await
        .unwrap();
    let row = |n: i64| rows.iter().find(|d| d.key.number == n).unwrap();
    assert_eq!(row(7).decided_at, Some(T0));
    assert_eq!(row(7).last_seen_at, T0 + Duration::minutes(20));
    assert_eq!(row(8).decided_at, None, "no decision row named");
});

store_matrix!(shadow_diff_mismatch_round_trips_both_kinds, |store: Arc<
    dyn Store,
>| async move {
    let k = key(7);
    let mut w = diff(&k, ShadowVerdict::Mismatch, "request round 2", T0);
    w.rule = "review_round";
    w.engine_kind = Some("request_review");
    w.old_kind = Some("note_review_wanted");
    w.old_reason = "told the owner a round is needed";
    let first = store.upsert_shadow_diff(&w).await.unwrap();
    assert_eq!(first.verdict, ShadowVerdict::Mismatch);
    assert_eq!(first.engine_kind.as_deref(), Some("request_review"));
    assert_eq!(first.old_kind.as_deref(), Some("note_review_wanted"));
    assert_eq!(first.old_reason, "told the owner a round is needed");
    w.now = T0 + Duration::minutes(1);
    let again = store.upsert_shadow_diff(&w).await.unwrap();
    assert_eq!((again.id, again.seen_count), (first.id, 2));
    // The old poller's kind changing is a new comparison: counting starts again.
    w.old_kind = Some("note_review_cap");
    w.now = T0 + Duration::minutes(2);
    let changed = store.upsert_shadow_diff(&w).await.unwrap();
    assert_eq!((changed.id, changed.seen_count), (first.id, 1));
    assert_eq!(changed.old_kind.as_deref(), Some("note_review_cap"));
    let rows = store
        .list_shadow_diffs(&ShadowDiffFilter {
            verdict: Some(ShadowVerdict::Mismatch),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0], changed);
});

store_matrix!(shadow_diff_upsert, |store: Arc<dyn Store>| async move {
    let k = key(7);
    let first = store
        .upsert_shadow_diff(&diff(&k, ShadowVerdict::EngineOnly, "failing", T0))
        .await
        .unwrap();
    assert_eq!(first.seen_count, 1);
    let again = store
        .upsert_shadow_diff(&diff(
            &k,
            ShadowVerdict::EngineOnly,
            "failing",
            T0 + Duration::minutes(1),
        ))
        .await
        .unwrap();
    assert_eq!((again.id, again.seen_count), (first.id, 2));
    let changed = store
        .upsert_shadow_diff(&diff(
            &k,
            ShadowVerdict::Match,
            "failing",
            T0 + Duration::minutes(2),
        ))
        .await
        .unwrap();
    assert_eq!(changed.id, first.id);
    assert_eq!(changed.seen_count, 1);
    assert_eq!(changed.verdict, ShadowVerdict::Match);
    assert_eq!(changed.first_seen_at, T0);
    assert_eq!(changed.last_seen_at, T0 + Duration::minutes(2));
    let k2 = key(8);
    store
        .upsert_shadow_diff(&diff(&k2, ShadowVerdict::OldOnly, "skip", T0))
        .await
        .unwrap();
    let olds = store
        .list_shadow_diffs(&ShadowDiffFilter {
            verdict: Some(ShadowVerdict::OldOnly),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(olds.len(), 1);
    assert_eq!(olds[0].key.number, 8);
    assert_eq!(
        store
            .list_shadow_diffs(&ShadowDiffFilter::default())
            .await
            .unwrap()
            .len(),
        2
    );
});

store_matrix!(prune_engine_log_prunes_shadow_diffs, |store: Arc<
    dyn Store,
>| async move {
    let (k1, k2) = (key(1), key(2));
    store
        .upsert_shadow_diff(&diff(&k1, ShadowVerdict::Match, "x", T0))
        .await
        .unwrap();
    store
        .upsert_shadow_diff(&diff(
            &k2,
            ShadowVerdict::Match,
            "x",
            T0 + Duration::days(40),
        ))
        .await
        .unwrap();
    let a = Act::new(&k1, "ci_note", "old");
    record(&store, &a, T0).await;
    let pruned = store
        .prune_engine_log(T0 + Duration::days(30), ENGINE_PRUNE_BATCH)
        .await
        .unwrap();
    assert_eq!(
        pruned,
        EnginePruned {
            actions: 1,
            snapshots: 0,
            shadow_diffs: 1,
            observations: 0,
        }
    );
    assert_eq!(
        store
            .list_shadow_diffs(&ShadowDiffFilter::default())
            .await
            .unwrap()
            .len(),
        1
    );
});

store_matrix!(
    shadow_diff_rule_filter_takes_sub_comparisons,
    |store: Arc<dyn Store>| async move {
        let k = key(7);
        for rule in [
            "auto_complete",
            "auto_complete:reopen",
            "auto_completeX",
            "ci_note",
        ] {
            let mut w = diff(&k, ShadowVerdict::Match, "r", T0);
            w.rule = rule;
            store.upsert_shadow_diff(&w).await.unwrap();
        }
        let mut got: Vec<String> = store
            .list_shadow_diffs(&ShadowDiffFilter {
                rule: Some("auto_complete".into()),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_iter()
            .map(|d| d.rule)
            .collect();
        got.sort();
        assert_eq!(got, vec!["auto_complete", "auto_complete:reopen"]);
    }
);

fn repo_key(repo: &str, number: i64) -> PrKey {
    PrKey {
        forge: "github".into(),
        host: "github.com".into(),
        repo_path: repo.into(),
        number,
    }
}

/// An observation of `key` finished at `at`; `failed` names the error class.
fn obs<'a>(
    key: &'a PrKey,
    at: OffsetDateTime,
    failed: Option<&'a str>,
) -> NewEngineObservation<'a> {
    NewEngineObservation {
        id: Uuid::now_v7(),
        key,
        reason: WorkReason::Reconcile,
        attempt: 0,
        started_at: at - Duration::seconds(2),
        finished_at: at,
        duration_ms: 1_200,
        outcome: if failed.is_some() {
            ObserveOutcome::Failed
        } else {
            ObserveOutcome::Ok
        },
        error_class: failed,
        error: failed.map(|_| "the credential lacks a permission: pull_requests=read"),
        prs_read: 0,
        written: 0,
        truncated: false,
        source: &RECONCILED,
    }
}

static RECONCILED: axle::store::Source = axle::store::Source {
    origin: axle::store::WorkOrigin::Reconcile,
    detail: None,
    reads: Vec::new(),
};

store_matrix!(observations_record_and_latest_per_repo, |store: Arc<
    dyn Store,
>| async move {
    let web = repo_key("acme/web", 0);
    let web_pr = repo_key("acme/web", 9);
    let api = repo_key("acme/api", 0);
    store
        .record_engine_observation(&obs(&web, T0, None))
        .await
        .unwrap();
    let mut failed = obs(&web, T0 + Duration::minutes(5), Some("missing_permission"));
    failed.reason = WorkReason::Nudge;
    failed.attempt = 2;
    store.record_engine_observation(&failed).await.unwrap();
    store
        .record_engine_observation(&obs(&web_pr, T0 + Duration::minutes(9), None))
        .await
        .unwrap();
    let mut api_ok = obs(&api, T0 + Duration::minutes(1), None);
    api_ok.truncated = true;
    api_ok.prs_read = 100;
    api_ok.written = 97;
    store.record_engine_observation(&api_ok).await.unwrap();

    let latest = store.latest_engine_observations().await.unwrap();
    assert_eq!(latest.len(), 2, "{latest:?}");
    assert_eq!(latest[0].id, api_ok.id);
    assert_eq!(latest[0].key, api);
    assert!(latest[0].truncated);
    assert_eq!((latest[0].prs_read, latest[0].written), (100, 97));
    assert_eq!(latest[0].outcome, ObserveOutcome::Ok);
    assert_eq!(latest[1].id, failed.id);
    assert_eq!(latest[1].outcome, ObserveOutcome::Failed);
    assert_eq!(latest[1].error_class.as_deref(), Some("missing_permission"));
    assert!(
        latest[1]
            .error
            .as_deref()
            .unwrap()
            .contains("pull_requests=read")
    );
    assert_eq!(latest[1].reason, WorkReason::Nudge);
    assert_eq!(latest[1].attempt, 2);
    assert_eq!(latest[1].duration_ms, 1_200);
    assert_eq!(latest[1].finished_at, T0 + Duration::minutes(5));
    assert_eq!(
        latest[1].started_at,
        T0 + Duration::minutes(5) - Duration::seconds(2)
    );
});

store_matrix!(observation_write_is_once_per_claim, |store: Arc<
    dyn Store,
>| async move {
    // The id is the claim's lease token: writing the same claim again keeps one row.
    let web = repo_key("acme/web", 0);
    let first = obs(&web, T0, None);
    store.record_engine_observation(&first).await.unwrap();
    let mut again = first.clone();
    again.outcome = ObserveOutcome::Failed;
    again.error_class = Some("transient");
    store.record_engine_observation(&again).await.unwrap();
    let tally = store
        .engine_observation_tally(T0 - Duration::hours(1))
        .await
        .unwrap();
    assert_eq!(
        tally,
        vec![ObservationTally {
            outcome: ObserveOutcome::Ok,
            error_class: None,
            origin: Some(axle::store::WorkOrigin::Reconcile),
            count: 1
        }]
    );
});

store_matrix!(
    observation_tally_counts_since,
    |store: Arc<dyn Store>| async move {
        let web = repo_key("acme/web", 0);
        for (at, failed) in [
            (T0 - Duration::hours(2), None),
            (T0 - Duration::hours(1), Some("missing_permission")),
            (T0 - Duration::minutes(10), Some("budget_capped")),
            (T0 - Duration::minutes(10), Some("budget_capped")),
            (T0 - Duration::minutes(5), None),
        ] {
            store
                .record_engine_observation(&obs(&web, at, failed))
                .await
                .unwrap();
        }
        let tally = store
            .engine_observation_tally(T0 - Duration::hours(1))
            .await
            .unwrap();
        let t = |outcome, class: Option<&str>, count| ObservationTally {
            outcome,
            error_class: class.map(str::to_string),
            origin: Some(axle::store::WorkOrigin::Reconcile),
            count,
        };
        assert_eq!(
            tally,
            vec![
                t(ObserveOutcome::Failed, Some("budget_capped"), 2),
                t(ObserveOutcome::Failed, Some("missing_permission"), 1),
                t(ObserveOutcome::Ok, None, 1),
            ]
        );
    }
);

store_matrix!(
    observation_error_is_truncated,
    |store: Arc<dyn Store>| async move {
        let web = repo_key("acme/web", 0);
        let long = "é".repeat(2000);
        let mut o = obs(&web, T0, Some("transient"));
        o.error = Some(&long);
        store.record_engine_observation(&o).await.unwrap();
        let latest = store.latest_engine_observations().await.unwrap();
        assert_eq!(
            latest[0].error.as_deref().unwrap().chars().count(),
            OBSERVATION_ERROR_MAX
        );
    }
);

store_matrix!(
    prune_drops_old_observations,
    |store: Arc<dyn Store>| async move {
        let web = repo_key("acme/web", 0);
        let api = repo_key("acme/api", 0);
        store
            .record_engine_observation(&obs(&web, T0 - Duration::days(31), None))
            .await
            .unwrap();
        store
            .record_engine_observation(&obs(&api, T0 - Duration::days(1), None))
            .await
            .unwrap();
        let pruned = store
            .prune_engine_log(T0 - Duration::days(30), ENGINE_PRUNE_BATCH)
            .await
            .unwrap();
        assert_eq!(pruned.observations, 1);
        let latest = store.latest_engine_observations().await.unwrap();
        assert_eq!(latest.len(), 1);
        assert_eq!(latest[0].key, api);
        // A batch of 1 deletes at most one row.
        for d in [40, 41] {
            store
                .record_engine_observation(&obs(&web, T0 - Duration::days(d), None))
                .await
                .unwrap();
        }
        let pruned = store
            .prune_engine_log(T0 - Duration::days(30), 1)
            .await
            .unwrap();
        assert_eq!(pruned.observations, 1);
    }
);

store_matrix!(list_engine_work_orders_leased_first, |store: Arc<
    dyn Store,
>| async move {
    let (a, b, c) = (
        repo_key("acme/a", 0),
        repo_key("acme/b", 0),
        repo_key("acme/c", 0),
    );
    enqueue(
        &store,
        &a,
        WorkReason::Reconcile,
        T0 + Duration::minutes(1),
        T0,
    )
    .await;
    enqueue(&store, &b, WorkReason::Reconcile, T0, T0).await;
    enqueue(
        &store,
        &c,
        WorkReason::Reconcile,
        T0 - Duration::minutes(1),
        T0,
    )
    .await;
    let leased = store.claim_engine_work(T0, LEASE).await.unwrap().unwrap();
    assert_eq!(leased.key, c);
    let rows = store.list_engine_work(10).await.unwrap();
    assert_eq!(
        rows.iter().map(|r| r.key.clone()).collect::<Vec<_>>(),
        vec![c, b, a]
    );
    assert_eq!(rows[0].state, WorkState::Leased);
    assert_eq!(store.list_engine_work(2).await.unwrap().len(), 2);
});

store_matrix!(
    snapshot_counts_per_repo,
    |store: Arc<dyn Store>| async move {
        let json = snapshot_json("aaa");
        for (repo, n, state) in [
            ("acme/web", 1, "open"),
            ("acme/web", 2, "merged"),
            ("acme/web", 3, "open"),
            ("acme/api", 9, "closed"),
        ] {
            let k = repo_key(repo, n);
            let mut w = write(&k, "aaa", &json, T0);
            w.state = state;
            store.upsert_pr_snapshot(&w).await.unwrap();
        }
        let counts = store.engine_snapshot_counts().await.unwrap();
        let c = |repo: &str, total, open| RepoSnapshotCount {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: repo.into(),
            total,
            open,
        };
        assert_eq!(counts, vec![c("acme/api", 1, 0), c("acme/web", 3, 2)]);
    }
);

store_matrix!(finish_logged_writes_with_the_finish_only, |store: Arc<
    dyn Store,
>| async move {
    let k = repo_key("acme/web", 0);
    enqueue(&store, &k, WorkReason::Reconcile, T0, T0).await;
    let w = store.claim_engine_work(T0, LEASE).await.unwrap().unwrap();
    let token = w.lease_token.unwrap();
    let mut o = obs(&k, T0, None);
    o.id = token;
    // A stale token finishes nothing and logs nothing.
    assert!(
        !store
            .finish_engine_work_logged(w.id, Uuid::now_v7(), WorkEnd::Done, T0, &o)
            .await
            .unwrap()
    );
    assert!(store.latest_engine_observations().await.unwrap().is_empty());
    // The live token finishes the row and logs it, once.
    assert!(
        store
            .finish_engine_work_logged(w.id, token, WorkEnd::Done, T0, &o)
            .await
            .unwrap()
    );
    assert!(
        !store
            .finish_engine_work_logged(w.id, token, WorkEnd::Done, T0, &o)
            .await
            .unwrap()
    );
    let latest = store.latest_engine_observations().await.unwrap();
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0].id, token);
    assert!(store.engine_work(&k).await.unwrap().is_none());
});

store_matrix!(latest_observations_keep_hosts_apart, |store: Arc<
    dyn Store,
>| async move {
    // The same path on two hosts is two repos.
    let a = repo_key("acme/web", 0);
    let b = PrKey {
        host: "ghe.example.com".into(),
        ..repo_key("acme/web", 0)
    };
    store
        .record_engine_observation(&obs(&a, T0, None))
        .await
        .unwrap();
    store
        .record_engine_observation(&obs(&b, T0 + Duration::minutes(1), Some("not_found")))
        .await
        .unwrap();
    let latest = store.latest_engine_observations().await.unwrap();
    assert_eq!(latest.len(), 2, "{latest:?}");
});

// The marks of one rule on several PRs, in one read: other rules and other PRs (another
// repository with the same number too) are left out.
store_matrix!(
    engine_marks_of_rule_reads_several_prs_at_once,
    |store: Arc<dyn Store>| async move {
        let (a, b, c) = (key(7), key(8), key(9));
        let other_repo = PrKey {
            repo_path: "reyemtech/other".into(),
            ..key(7)
        };
        let paused = serde_json::json!({"paused": true});
        let held = serde_json::json!({"main_red": "m1"});
        for (k, rule, detail, at) in [
            (&a, "auto_merge", &paused, T0),
            (&b, "auto_merge", &paused, T0 + Duration::minutes(1)),
            (&a, "ci_note", &held, T0),
            (&c, "auto_merge", &paused, T0),
            (&other_repo, "auto_merge", &paused, T0),
        ] {
            assert!(
                store
                    .put_engine_mark(&EngineMarkWrite {
                        key: k,
                        head_sha: "any",
                        rule,
                        detail,
                        now: at,
                    })
                    .await
                    .unwrap()
            );
        }
        let marks = store
            .engine_marks_of_rule("auto_merge", &[a.clone(), b.clone()])
            .await
            .unwrap();
        assert_eq!(
            marks
                .iter()
                .map(|m| (m.key.clone(), m.rule.clone()))
                .collect::<Vec<_>>(),
            vec![
                (a.clone(), "auto_merge".to_string()),
                (b, "auto_merge".to_string())
            ]
        );
        assert!(
            store
                .engine_marks_of_rule("auto_merge", &[])
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store
                .engine_marks_of_rule("ci_note", &[a.clone(), other_repo])
                .await
                .unwrap()
                .len(),
            1
        );
    }
);

async fn enqueue_from(
    store: &Arc<dyn Store>,
    key: &PrKey,
    origin: axle::store::WorkOrigin,
    detail: Option<&str>,
    not_before: OffsetDateTime,
) -> EngineWork {
    store
        .enqueue_engine_work(&NewEngineWork {
            key,
            reason: WorkReason::Nudge,
            origin,
            origin_detail: detail,
            not_before,
            now: T0,
        })
        .await
        .unwrap()
}

store_matrix!(claim_takes_the_highest_priority_first, |store: Arc<
    dyn Store,
>| async move {
    use axle::store::WorkOrigin;
    // The reconcile row is due longest, yet runs last.
    enqueue_from(
        &store,
        &key(1),
        WorkOrigin::Reconcile,
        None,
        T0 - Duration::minutes(30),
    )
    .await;
    enqueue_from(
        &store,
        &key(2),
        WorkOrigin::Webhook,
        Some("push"),
        T0 - Duration::minutes(5),
    )
    .await;
    enqueue_from(&store, &key(3), WorkOrigin::Manual, None, T0).await;
    enqueue_from(&store, &key(4), WorkOrigin::Rule, None, T0).await;
    // Not due yet: not claimed whatever its priority.
    enqueue_from(
        &store,
        &key(5),
        WorkOrigin::Manual,
        None,
        T0 + Duration::minutes(1),
    )
    .await;
    let mut order = Vec::new();
    while let Some(w) = store.claim_engine_work(T0, LEASE).await.unwrap() {
        order.push((w.key.number, w.origin, w.priority));
    }
    assert_eq!(
        order,
        vec![
            (3, WorkOrigin::Manual, 30),
            (4, WorkOrigin::Rule, 20),
            (2, WorkOrigin::Webhook, 10),
            (1, WorkOrigin::Reconcile, 0),
        ]
    );
});

store_matrix!(enqueue_keeps_the_highest_priority, |store: Arc<
    dyn Store,
>| async move {
    use axle::store::WorkOrigin;
    let k = key(7);
    let w = enqueue_from(
        &store,
        &k,
        WorkOrigin::Webhook,
        Some("push delivery d1"),
        T0,
    )
    .await;
    assert_eq!((w.priority, w.origin), (10, WorkOrigin::Webhook));
    assert_eq!(w.origin_detail.as_deref(), Some("push delivery d1"));
    // A lower one never lowers it, nor replaces its origin.
    let w = enqueue_from(&store, &k, WorkOrigin::Reconcile, None, T0).await;
    assert_eq!((w.priority, w.origin), (10, WorkOrigin::Webhook));
    assert_eq!(w.origin_detail.as_deref(), Some("push delivery d1"));
    // An equal one takes its place (the newer delivery); a higher one raises it.
    let w = enqueue_from(
        &store,
        &k,
        WorkOrigin::Webhook,
        Some("push delivery d2"),
        T0,
    )
    .await;
    assert_eq!(w.origin_detail.as_deref(), Some("push delivery d2"));
    let w = enqueue_from(&store, &k, WorkOrigin::Manual, None, T0).await;
    assert_eq!(
        (w.priority, w.origin, w.origin_detail),
        (30, WorkOrigin::Manual, None)
    );
    let w = enqueue_from(&store, &k, WorkOrigin::Rule, None, T0).await;
    assert_eq!((w.priority, w.origin), (30, WorkOrigin::Manual));
    // While leased, the row keeps the running attempt's priority (a lease that runs out is
    // claimed again at it); what is queued meanwhile is the run after it, at its own.
    let claimed = store.claim_engine_work(T0, LEASE).await.unwrap().unwrap();
    assert_eq!(claimed.origin, WorkOrigin::Manual);
    let w = enqueue_from(&store, &k, WorkOrigin::Reconcile, None, T0).await;
    assert_eq!((w.priority, w.origin), (30, WorkOrigin::Manual));
    let expired = T0 + LEASE + Duration::seconds(1);
    let reclaimed = store
        .claim_engine_work(expired, LEASE)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (reclaimed.priority, reclaimed.origin),
        (30, WorkOrigin::Manual)
    );
    store
        .finish_engine_work(
            reclaimed.id,
            reclaimed.lease_token.unwrap(),
            WorkEnd::Done,
            expired,
        )
        .await
        .unwrap();
    let next = store.engine_work(&k).await.unwrap().unwrap();
    assert_eq!((next.priority, next.origin), (0, WorkOrigin::Reconcile));
    // A failed attempt retries at its own priority, or as what was queued meanwhile when
    // that is higher, on that one's schedule (a nudge's: now).
    let retry = WorkEnd::Retry {
        not_before: T0 + Duration::hours(1),
        error_class: "budget_capped",
        error: "capped",
    };
    let c = store
        .claim_engine_work(expired, LEASE)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(c.origin, WorkOrigin::Reconcile);
    enqueue_from(&store, &k, WorkOrigin::Webhook, Some("push d3"), expired).await;
    store
        .finish_engine_work(c.id, c.lease_token.unwrap(), retry, expired)
        .await
        .unwrap();
    let w = store.engine_work(&k).await.unwrap().unwrap();
    assert_eq!(
        (w.priority, w.origin, w.origin_detail.as_deref()),
        (10, WorkOrigin::Webhook, Some("push d3"))
    );
    assert!(w.not_before <= expired, "runs now, not at the reset");
    let c = store
        .claim_engine_work(expired, LEASE)
        .await
        .unwrap()
        .unwrap();
    enqueue_from(&store, &k, WorkOrigin::Reconcile, None, expired).await;
    store
        .finish_engine_work(c.id, c.lease_token.unwrap(), retry, expired)
        .await
        .unwrap();
    let w = store.engine_work(&k).await.unwrap().unwrap();
    assert_eq!((w.priority, w.origin), (10, WorkOrigin::Webhook));
    assert_eq!(w.not_before, T0 + Duration::hours(1));
});

store_matrix!(
    sources_round_trip_and_filter,
    |store: Arc<dyn Store>| async move {
        use axle::store::{ReadPath, Source, WorkOrigin};
        let web = repo_key("acme/web", 0);
        let hook = Source {
            origin: WorkOrigin::Webhook,
            detail: Some("pull_request delivery 72d3".into()),
            reads: vec![ReadPath::Graphql, ReadPath::Rest],
        };
        let mut o = obs(&web, T0, None);
        o.source = &hook;
        store.record_engine_observation(&o).await.unwrap();
        let latest = store.latest_engine_observations().await.unwrap();
        assert_eq!(latest[0].source.as_ref(), Some(&hook));
        let tally = store
            .engine_observation_tally(T0 - Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(tally[0].origin, Some(WorkOrigin::Webhook));

        let manual = Source {
            origin: WorkOrigin::Manual,
            detail: None,
            reads: vec![ReadPath::Graphql],
        };
        let detail = serde_json::json!({});
        let write = |number: i64, source: Option<&'static Source>| {
            let store = store.clone();
            let detail = detail.clone();
            async move {
                let k = repo_key("acme/web", number);
                store
                    .record_engine_action(&EngineActionWrite {
                        key: &k,
                        head_sha: "aaa",
                        rule: "ci_note",
                        task_id: None,
                        decision: DecisionKind::Skip,
                        action_kind: None,
                        idempotency_key: None,
                        reason: "nothing to do",
                        mode: ActionMode::Shadow,
                        outcome: ActionOutcome::Skipped,
                        error_class: None,
                        credential: None,
                        detail: &detail,
                        source,
                        now: T0,
                    })
                    .await
                    .unwrap()
            }
        };
        let hook: &'static Source = Box::leak(Box::new(hook));
        let manual: &'static Source = Box::leak(Box::new(manual));
        assert_eq!(write(1, Some(hook)).await.source.as_ref(), Some(hook));
        write(2, Some(manual)).await;
        write(3, None).await;
        // A repeat records the newest source.
        assert_eq!(write(2, Some(hook)).await.source.as_ref(), Some(hook));
        write(2, Some(manual)).await;
        let numbers = |source: Option<&str>| {
            let store = store.clone();
            let source = source.map(str::to_string);
            async move {
                let mut n: Vec<i64> = store
                    .list_engine_actions(&EngineActionFilter {
                        source,
                        ..EngineActionFilter::default()
                    })
                    .await
                    .unwrap()
                    .iter()
                    .map(|a| a.key.number)
                    .collect();
                n.sort();
                n
            }
        };
        assert_eq!(numbers(None).await, vec![1, 2, 3]);
        assert_eq!(numbers(Some("webhook")).await, vec![1]);
        assert_eq!(numbers(Some("manual")).await, vec![2]);
        assert_eq!(numbers(Some("graphql")).await, vec![1, 2]);
        assert_eq!(numbers(Some("rest")).await, vec![1]);
        assert_eq!(numbers(Some("reconcile")).await, Vec::<i64>::new());
        let unrecorded = store
            .list_engine_actions(&EngineActionFilter::default())
            .await
            .unwrap()
            .into_iter()
            .find(|a| a.key.number == 3)
            .unwrap();
        assert_eq!(unrecorded.source, None);
    }
);

store_matrix!(engine_action_cursor_pages_without_gaps, |store: Arc<
    dyn Store,
>| async move {
    // Five rows, two sharing a first sighting: the (first_seen_at, id) cursor walks all of
    // them in list order, two at a time, with no row twice and none skipped.
    let keys: Vec<PrKey> = (1..=5).map(key).collect();
    let mut ids = Vec::new();
    for (i, k) in keys.iter().enumerate() {
        let at = T0 + Duration::minutes(i.min(3) as i64);
        ids.push(record(&store, &Act::new(k, "ci_note", "r"), at).await.id);
    }
    let all = store
        .list_engine_actions(&EngineActionFilter::default())
        .await
        .unwrap();
    assert_eq!(all.len(), 5);
    let mut walked = Vec::new();
    let mut before = None;
    loop {
        let page = store
            .list_engine_actions(&EngineActionFilter {
                before,
                limit: 2,
                ..Default::default()
            })
            .await
            .unwrap();
        walked.extend(page.iter().map(|r| r.id));
        if page.len() < 2 {
            break;
        }
        let last = page.last().unwrap();
        before = Some((last.first_seen_at, last.id));
    }
    assert_eq!(walked, all.iter().map(|r| r.id).collect::<Vec<_>>());
    // The idempotency-key filter finds one row.
    let mut a = Act::new(&keys[0], "manual", "by hand");
    a.idem = Some("manual:k1");
    let manual = record(&store, &a, T0 + Duration::hours(1)).await;
    let found = store
        .list_engine_actions(&EngineActionFilter {
            idempotency_key: Some("manual:k1".into()),
            include_terminal_skips: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        found.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![manual.id]
    );
});

store_matrix!(shadow_diff_cursor_pages_without_gaps, |store: Arc<
    dyn Store,
>| async move {
    // Paged by first sighting, a rewrite between pages moves nothing.
    for n in 1..=5 {
        let at = T0 + Duration::minutes(n.min(3));
        store
            .upsert_shadow_diff(&diff(&key(n), ShadowVerdict::Match, "skip", at))
            .await
            .unwrap();
    }
    let all = store
        .list_shadow_diffs(&ShadowDiffFilter::default())
        .await
        .unwrap();
    let mut walked = Vec::new();
    let mut before = None;
    loop {
        let page = store
            .list_shadow_diffs(&ShadowDiffFilter {
                by_first_seen: true,
                before,
                limit: 2,
                ..Default::default()
            })
            .await
            .unwrap();
        walked.extend(page.iter().map(|r| r.id));
        if page.len() < 2 {
            break;
        }
        // A rule pass rewrites an older row mid-walk: it keeps its place.
        if walked.len() == 2 {
            store
                .upsert_shadow_diff(&diff(
                    &key(1),
                    ShadowVerdict::Match,
                    "skip",
                    T0 + Duration::hours(1),
                ))
                .await
                .unwrap();
        }
        let last = page.last().unwrap();
        before = Some((last.first_seen_at, last.id));
    }
    assert_eq!(walked.len(), 5);
    let mut newest_first: Vec<_> = all.iter().map(|r| (r.first_seen_at, r.id)).collect();
    newest_first.sort_by(|a, b| b.cmp(a));
    assert_eq!(
        walked,
        newest_first
            .into_iter()
            .map(|(_, id)| id)
            .collect::<Vec<_>>()
    );
});

// A gone mark per PR: a later mark replaces an earlier one (never the reverse), a mark
// from a read no newer than a stored snapshot is refused, a sweep clears only the marks a
// stored snapshot is as new as, and a repo lists and sweeps only its own.
store_matrix!(
    pr_gone_marks_and_clears,
    |store: Arc<dyn Store>| async move {
        let gone = || store.repo_prs_gone("github", "github.com", "reyemtech/axle");
        let sweep = || store.clear_found_prs("github", "github.com", "reyemtech/axle");
        assert!(gone().await.unwrap().is_empty());
        store.mark_pr_gone(&key(9), T0).await.unwrap();
        store.mark_pr_gone(&key(3), T0).await.unwrap();
        store.mark_pr_gone(&elsewhere_repo(), T0).await.unwrap();
        assert_eq!(gone().await.unwrap(), vec![(3, T0), (9, T0)]);
        let later = T0 + Duration::hours(1);
        store.mark_pr_gone(&key(9), later).await.unwrap();
        store.mark_pr_gone(&key(9), T0).await.unwrap();
        assert_eq!(gone().await.unwrap(), vec![(3, T0), (9, later)]);
        // A snapshot of 9 read before its newest mark clears nothing; one as new clears it.
        let json = snapshot_json("aaa");
        store
            .upsert_pr_snapshot(&write(&key(9), "aaa", &json, T0))
            .await
            .unwrap();
        assert_eq!(sweep().await.unwrap(), 0);
        store
            .upsert_pr_snapshot(&write(&key(9), "aaa", &json, later))
            .await
            .unwrap();
        assert_eq!(sweep().await.unwrap(), 1);
        assert_eq!(gone().await.unwrap(), vec![(3, T0)]);
        // A "not found" read that started no later than the stored snapshot: no mark.
        store.mark_pr_gone(&key(9), later).await.unwrap();
        assert_eq!(gone().await.unwrap(), vec![(3, T0)]);
        let e = elsewhere_repo();
        assert_eq!(
            store
                .repo_prs_gone(&e.forge, &e.host, &e.repo_path)
                .await
                .unwrap(),
            vec![(0, T0)]
        );
    }
);

// A snapshot is as new as its read's start, not as when it was stored: one read at T0 and
// stored (taken) after a "not found" read at T1 neither clears T1's mark nor blocks it.
store_matrix!(
    pr_gone_orders_by_read_start,
    |store: Arc<dyn Store>| async move {
        let gone = || store.repo_prs_gone("github", "github.com", "reyemtech/axle");
        let sweep = || store.clear_found_prs("github", "github.com", "reyemtech/axle");
        let t1 = T0 + Duration::seconds(30);
        let t2 = T0 + Duration::minutes(1);
        store.mark_pr_gone(&key(9), t1).await.unwrap();
        let read_at_t0 = serde_json::json!({ "read_started_at": "2026-12-09T09:00:00Z" });
        store
            .upsert_pr_snapshot(&write(&key(9), "aaa", &read_at_t0, t2))
            .await
            .unwrap();
        assert_eq!(sweep().await.unwrap(), 0);
        assert_eq!(gone().await.unwrap(), vec![(9, t1)]);
        // Nor does that snapshot refuse a later mark from a read after its start.
        store
            .upsert_pr_snapshot(&write(&key(4), "aaa", &read_at_t0, t2))
            .await
            .unwrap();
        store.mark_pr_gone(&key(4), t1).await.unwrap();
        assert_eq!(gone().await.unwrap(), vec![(4, t1), (9, t1)]);
        // A read that started after the mark clears it, whenever it was stored.
        let read_at_t2 = serde_json::json!({ "read_started_at": "2026-12-09T09:01:00.250Z" });
        store
            .upsert_pr_snapshot(&write(&key(9), "bbb", &read_at_t2, t2))
            .await
            .unwrap();
        assert_eq!(sweep().await.unwrap(), 1);
        assert_eq!(gone().await.unwrap(), vec![(4, t1)]);
        // Microseconds count: a read 500 µs before a mark neither refuses nor clears it.
        let t3 = T0 + Duration::minutes(2) + Duration::microseconds(700);
        let just_before = serde_json::json!({ "read_started_at": "2026-12-09T09:02:00.0002Z" });
        store
            .upsert_pr_snapshot(&write(&key(6), "aaa", &just_before, t3))
            .await
            .unwrap();
        store.mark_pr_gone(&key(6), t3).await.unwrap();
        assert_eq!(sweep().await.unwrap(), 0);
        assert_eq!(gone().await.unwrap(), vec![(4, t1), (6, t3)]);
    }
);

store_matrix!(approval_and_pause_marks_live_side_by_side, |store: Arc<
    dyn Store,
>| async move {
    use axle::delivery::engine::approval::{
        APPROVAL_MARK_HEAD, APPROVAL_MARK_RULE, Scope, approval_of,
    };
    let k = key(7);
    let scope = Scope::new("aaa", &[], true, vec!["src/store/**".into()]);
    let approve = serde_json::json!({"approved": true, "at": "t1", "scope": scope});
    let withdraw = serde_json::json!({"approved": false, "at": "t3"});
    let pause = serde_json::json!({"paused": true, "at": "t2"});
    let approval = |detail, at| EngineMarkWrite {
        key: &k,
        head_sha: APPROVAL_MARK_HEAD,
        rule: APPROVAL_MARK_RULE,
        detail,
        now: at,
    };
    // As `set_merge_approval` writes it: put, else replace the whole detail.
    let write = |m: EngineMarkWrite<'_>| {
        let store = store.clone();
        let detail = m.detail.clone();
        let now = m.now;
        let k = m.key.clone();
        async move {
            let m = EngineMarkWrite {
                key: &k,
                head_sha: APPROVAL_MARK_HEAD,
                rule: APPROVAL_MARK_RULE,
                detail: &detail,
                now,
            };
            if !store.put_engine_mark(&m).await.unwrap() {
                store.update_engine_mark(&m).await.unwrap();
            }
        }
    };
    write(approval(&approve, T0)).await;
    store
        .merge_engine_mark(&EngineMarkWrite {
            key: &k,
            head_sha: "any",
            rule: "auto_merge",
            detail: &pause,
            now: T0 + Duration::minutes(1),
        })
        .await
        .unwrap();
    let marks = store.engine_marks(&k).await.unwrap();
    assert_eq!(marks.len(), 2, "{marks:?}");
    assert_eq!(approval_of(&marks), Some(scope.clone()));
    let paused = marks.iter().find(|m| m.rule == "auto_merge").unwrap();
    assert_eq!(paused.detail, pause, "the approval leaves the pause alone");
    // Withdrawing replaces the detail: no scope is left behind.
    write(approval(&withdraw, T0 + Duration::minutes(2))).await;
    let marks = store.engine_marks(&k).await.unwrap();
    assert_eq!(marks.len(), 2);
    let m = marks.iter().find(|m| m.rule == APPROVAL_MARK_RULE).unwrap();
    assert_eq!(m.detail, withdraw);
    assert_eq!(approval_of(&marks), None);
    assert_eq!(
        marks
            .iter()
            .find(|m| m.rule == "auto_merge")
            .unwrap()
            .detail,
        pause
    );
    // Approving again stores the new scope.
    write(approval(&approve, T0 + Duration::minutes(3))).await;
    assert_eq!(
        approval_of(&store.engine_marks(&k).await.unwrap()),
        Some(scope)
    );
});
